//! 菜单栏状态显示与设置菜单（NSStatusItem + NSMenu）。
//!
//! ## 线程约束
//!
//! AppKit 的所有 UI 调用都必须在主线程。而录音状态是在工作线程里变化的，
//! 所以这里不做跨线程调用：工作线程只更新一个原子变量，主线程用定时器
//! 轮询它并刷新标题。这比 `dispatch_async` 到主队列更简单，也不需要
//! 在回调里持有 Objective-C 对象。
//!
//! 另外：`NSStatusItem` 需要 `NSApplication` 已初始化并在跑事件循环。
//! 所以 `main` 的主线程改跑 `NSApplication::run()`，不再是裸 CFRunLoop。
//! 按键监听的 `CGEventTap` 在自己的线程上带独立 run loop，不受影响。
//!
//! ## 菜单为什么每次打开都重建
//!
//! 输入设备列表会随耳机插拔变化。菜单只在 `install()` 时建一次的话，插上
//! 耳机后列表就是错的。走 `NSMenuDelegate::menuNeedsUpdate:`，每次展开前
//! 重新枚举——这也是 AppKit 里做动态菜单的正规姿势。

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSControl,
    NSControlStateValueOff, NSControlStateValueOn, NSMenu, NSMenuDelegate, NSMenuItem,
    NSPopUpButton, NSStatusBar, NSStatusItem, NSTextField, NSVariableStatusItemLength, NSView,
    NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer};

use crate::asr::AsrLang;
use crate::config::{self, Trigger};
use crate::download;
use crate::i18n::{self, Key, Lang};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Idle = 0,
    Recording = 1,
    Transcribing = 2,
}

static STATUS: AtomicU8 = AtomicU8::new(0);
/// 录音时长，单位秒。让菜单栏能显示「● 12s」而不只是「● 」。
/// 用 `u32`：10 分钟和 15 分钟都会超过 `u8` 的 255，停在 255 会让菜单冻在 4 分 15 秒。
static SECS: AtomicU32 = AtomicU32::new(0);

/// 数据目录，供「打开数据目录 / 查看日志」两项使用。
static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();
/// 上一次建菜单时枚举到的设备列表。点击回调按下标取名字——必须用建菜单
/// 那一刻的快照，不能重新枚举，否则期间插拔设备会选错。
static DEVICE_SNAPSHOT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// 「下载完成后要不要自动切到泰语」。
///
/// 下载要好几分钟，用户完全可能中途改主意点回 Auto。没有这个标志的话，
/// 下载线程完成时会无条件把识别语言写成泰语，**把用户后来的选择覆盖掉**。
///
/// ⚠️ **必须是 Mutex，不能是 AtomicBool。** 原子量只保证单次读写有序，
/// 保证不了「读意图 + 改配置」这两步之间没人插队：
///
/// ```text
/// 下载线程: 读到 want=true ──────────────────► 写配置 Thai（晚了一步）
/// 主线程:            用户点 Auto, want=false, 写配置 Auto
/// ```
///
/// 结果是用户明确选的 Auto 被推翻。把「判断 + 落配置」整段放进同一把锁，
/// 两条路径（`on_thai_installed` 和 Auto 菜单项）都持它，才真的互斥。
static THAI_INTENT: Mutex<bool> = Mutex::new(false);

/// 泰语模型装好之后调用（由下载器在安装记录落地后回调）。
///
/// **只在用户此刻仍然想要泰语时才切**——见 `THAI_INTENT`。
pub fn on_thai_installed() {
    let intent = THAI_INTENT.lock().unwrap();
    if *intent {
        config::update(|c| c.asr_lang = AsrLang::Thai);
        log::info!("泰语模型已安装，识别语言切到泰语（下次录音生效）");
    } else {
        log::info!("泰语模型已安装；用户期间改选了别的语言，识别语言保持不变");
    }
}

/// 「Qwen3 下载完成后要不要自动切过去」——和 `THAI_INTENT` 同一个理由：
/// 下载要几分钟，用户可能中途改选了 SenseVoice 或另一档，
/// 完成回调不能无条件把识别引擎改掉。判断 + 落配置在同一把锁里。
static QWEN3_INTENT: Mutex<Option<crate::qwen3::Qwen3Model>> = Mutex::new(None);

/// Qwen3 模型装好之后调用（下载线程在安装记录落地后回调）。
pub fn on_qwen3_installed(m: crate::qwen3::Qwen3Model) {
    let mut intent = QWEN3_INTENT.lock().unwrap_or_else(|e| e.into_inner());
    if *intent == Some(m) {
        *intent = None;
        switch_to_qwen3(m);
    } else {
        log::info!("{} 已安装；用户期间没选它（或改了主意），识别引擎保持不变", m.label());
    }
}

/// T3.5.9 方案 B-lite：升级空档里，`main.rs` 启动时发现「模型还在、运行时版本
/// 换了」会后台静默补下运行时，并把配置临时降级成 SenseVoice（同「没装好」那条
/// 老路径）。这个 flag 记住「补完之后要不要自动换回去」——和 `QWEN3_INTENT`
/// 同一个理由：下载要几十秒，期间用户可能已经在设置里手动选了别的引擎，
/// 那种情况下不该在用户选完之后又被这次恢复强行换回去。
static QWEN3_RECOVERING: Mutex<Option<crate::qwen3::Qwen3Model>> = Mutex::new(None);

/// 记一下「正在因为升级空档补运行时，补完要换回 {m}」。`main.rs` 发起后台
/// 下载之前调用。
pub fn note_qwen3_runtime_recovering(m: crate::qwen3::Qwen3Model) {
    *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
}

/// 用户做了一个关于识别引擎的明确选择——选 SenseVoice、选另一档 Qwen3 模型、
/// 或者任何会改 `asr_backend` / `qwen3_model` 的入口——这个选择之后，之前任何
/// 「还在等运行时补上」的恢复线索都该作废。
///
/// ⚠️ **PR #106 评审第 3 轮阻塞项**：第 2 轮只清了内存里的 `QWEN3_RECOVERING`，
/// 没清跨启动的磁盘标记（`qwen3::clear_recovering_marker`）。标记比内存 flag
/// 活得更久——用户在恢复窗口期选了别的引擎之后，如果进程这时被杀/下载本身失败，
/// 标记会原样留在磁盘上；未来某次启动重新出现 gap（比如下一次 `SPEECH_VERSION`
/// 升级）时，`recovery_decision` 只看 `marker_present`，会把用户早就放弃的那个
/// 模型**又恢复回来**，装好后 `should_switch_back` 判 true，把用户明确选过的
/// 引擎在持久化层面强行换掉。两处都要清，所以收敛到这一个函数，不要分散写。
///
/// 所有会改 `asr_backend` / `qwen3_model` 的入口都要调用它：
/// `switch_to_qwen3`（覆盖「用户选了已经装好的模型」「下载完成后切过去」两条路）、
/// 「选 SenseVoice」分支、「选一档还没装好的模型，开始下载」分支。
fn abandon_qwen3_recovery() {
    *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    crate::qwen3::clear_recovering_marker();
}

/// 升级空档恢复完成时，该不该真的换回 speech_swift——纯函数，测试钉住
/// （PR #106 评审非阻塞①）。
///
/// `recovering`：`QWEN3_RECOVERING` 的快照（这是不是我们自己发起的恢复）。
/// `intent`：`QWEN3_INTENT` 的快照——**恢复窗口期内用户在下拉框里重选了同一个
/// 模型**是一个真实场景：点击处理会无条件清掉 `QWEN3_RECOVERING`（同一个模型
/// 已经在装，`qwen3::start` 会去重、不会起第二个下载线程，但回调还是原来那个
/// `on_qwen3_runtime_recovered`，不是用户点击那条路径期望的 `on_qwen3_installed`）。
/// 只看 `QWEN3_RECOVERING` 会把这种「用户选的其实是同一个模型」误判成
/// 「用户选了别的」，于是**不换回去**——明明用户要的就是这个模型。
/// 两条线索任一对上这个 `m` 就该换。
fn should_switch_back(
    recovering: Option<crate::qwen3::Qwen3Model>,
    intent: Option<crate::qwen3::Qwen3Model>,
    m: crate::qwen3::Qwen3Model,
) -> bool {
    recovering == Some(m) || intent == Some(m)
}

/// 升级空档的运行时补完之后调用（`qwen3::start` 的安装成功回调）。
/// **磁盘标记此时还在**（FU-21）：`qwen3::install` 不再清它，要等回切落盘之后
/// （`switch_to_qwen3`）或用户放弃恢复时才清，免得「运行时已装好、回切未落盘」时丢线索。
/// 这个函数要做的是：这一次装好之后，
/// 要不要真的把识别引擎切回去。
pub fn on_qwen3_runtime_recovered(m: crate::qwen3::Qwen3Model) {
    let recovering = {
        let mut r = QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner());
        let v = *r;
        if v == Some(m) {
            *r = None;
        }
        v
    };
    let intent = {
        let mut i = QWEN3_INTENT.lock().unwrap_or_else(|e| e.into_inner());
        let v = *i;
        if v == Some(m) {
            *i = None;
        }
        v
    };
    if should_switch_back(recovering, intent, m) {
        log::info!("{} 运行时补完，换回 speech_swift", m.label());
        switch_to_qwen3(m);
    } else {
        log::info!("{} 运行时补完；用户已经手动选了别的引擎，不强行换回", m.label());
        // 安装核心不再清标记（FU-21）；不回切时由这里收尾，免得标记残留误触发下次回切。
        abandon_qwen3_recovery();
    }
}

/// FU-21：启动时发现「运行时已装好、标记还在」，直接回切（不下载）。
pub fn switch_back_after_interrupted_recovery(m: crate::qwen3::Qwen3Model) {
    switch_to_qwen3(m);
}

/// 把识别引擎切到某一档 Qwen3（已确认装好）。常驻开着就顺手预热。
fn switch_to_qwen3(m: crate::qwen3::Qwen3Model) {
    // 任何切到某一档 Qwen3 的路径都经过这里（用户点了已装好的模型、下载完成后
    // 自动切过去、恢复完成换回去）——收在这一处清掉恢复线索，不用在每个调用点
    // 分别记得清（PR #106 评审第 3 轮）。
    // FU-21：先把回切落盘，**再**清恢复标记——反过来的话，两步之间退出就丢了线索。
    let saved = config::update(|c| {
        c.asr_backend = crate::engine::AsrBackend::SpeechSwift;
        c.qwen3_model = m;
    });
    if saved {
        abandon_qwen3_recovery();
    } else {
        // L1：没落盘就保留标记，下次启动 SwitchBack 再来一遍
        *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        log::warn!("回切配置保存失败：保留恢复标记，下次启动重试");
    }
    let resident = config::get().qwen3_resident;
    log::info!(
        "识别引擎改为 {}（{}，下次录音生效）",
        m.label(),
        if resident { "常驻" } else { "逐次调用" }
    );
    if resident {
        crate::qwen3::warm_async(m);
    }
}

// 菜单项的 tag。用一个 action 加 tag 分发，省掉十几个 ObjC 方法。
/// 开始 / 停止录音。放在菜单第一项——**这是触发键失灵时唯一的出路**，
/// v0.2.0 漏了它，结果录音开起来就只能靠快捷键停，或者干脆退出程序。
/// Mac App Store 沙箱版（feature `app-store`）：菜单里隐藏 MAS 子集不提供的项
/// （模式 / 翻译 / 说话 / 触发键 / Qwen3 常驻 / 自动上屏）。默认构建恒为 false，菜单不变。
const MAS: bool = cfg!(feature = "app-store");
const TAG_TOGGLE: isize = 0;
const TAG_AUTO_PASTE: isize = 1;
const TAG_OPEN_DATA: isize = 2;
const TAG_OPEN_LOG: isize = 3;
const TAG_QUIT: isize = 4;
const TAG_TRIGGER_BASE: isize = 100;
const TAG_RETENTION_BASE: isize = 200;
const TAG_UI_LANG_BASE: isize = 300;
const TAG_ASR_LANG_BASE: isize = 400;
const TAG_MODE_BASE: isize = 500;
/// 「输入法输出」（翻译）子菜单：550 + `InputTranslate::ALL` 下标。
/// 留在模式（500..）与语系（600..）之间的空档里，两边的 `checked_sub` 解码都撞不上它。
const TAG_TRANSLATE_BASE: isize = 550;
const TAG_STYLE_BASE: isize = 600;
const TAG_TONE_BASE: isize = 700;
/// 说话 → 语速：750 + `RATE_OPTIONS` 下标（落在语气段 700.. 的空档里，`TONE_OPTIONS.get` 取不到）。
const TAG_RATE_BASE: isize = 750;
/// 语速选项（`tts_rate`）。1.0 是默认，命令行与原来相同。
const RATE_OPTIONS: [f32; 5] = [0.9, 1.0, 1.1, 1.2, 1.3];
const TAG_VOICE_BASE: isize = 800;
/// 音色 tag 的区间宽度：`800..900`。**音色最多列 100 条**——再多就会撞进
/// `TAG_ASR_ENGINE_BASE`（900）/ `TAG_QWEN3_DL_BASE`（950），点音色变成切识别引擎。
/// （PR #93 评审 Nit：原来 `checked_sub(TAG_VOICE_BASE)` 没有上界。）
const VOICE_TAG_SPAN: usize = (TAG_ASR_ENGINE_BASE - TAG_VOICE_BASE) as usize;
const TAG_CORRECT_TERMS: isize = 5;
const TAG_OPEN_TERMS: isize = 6;
const TAG_START_SIDECAR: isize = 7;
const TAG_OPEN_COMMANDS: isize = 8;
const TAG_OPEN_SETTINGS: isize = 9;
const TAG_LAUNCH_AT_LOGIN: isize = 10;
const TAG_RECORD_CUE: isize = 11;
/// 菜单栏：Qwen3-ASR 常驻开关。
const TAG_QWEN3_RESIDENT: isize = 12;
/// Agent24 配对 / 撤销（设置窗口），与断开停听时「恢复独立模式」（菜单栏）。T6.1.2。
const TAG_A24_PAIR: isize = 13;
const TAG_A24_UNPAIR: isize = 14;
const TAG_RESUME_STANDALONE: isize = 15;
/// 自更新：「检查更新」与「更新到 vX.Y.Z」（`update.rs`；App Store 版没有）。
#[cfg_attr(feature = "app-store", allow(dead_code))]
const TAG_UPDATE_CHECK: isize = 16;
#[cfg_attr(feature = "app-store", allow(dead_code))]
const TAG_UPDATE_INSTALL: isize = 17;
/// 设置窗口「语音识别」下拉框：`+0` SenseVoice，`+1` / `+2` = `Qwen3Model::ALL` 的下标 + 1。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000）——`handle` 里 `t >= TAG_DEVICE_BASE` 会吞掉一切更大的 tag。
const TAG_ASR_ENGINE_BASE: isize = 900;
/// 设置窗口里每个 Qwen3 模型那一行的按钮（下载 / 取消 / 重试），`+` 模型下标。
const TAG_QWEN3_DL_BASE: isize = 950;
/// SenseVoice+VAD 下载组一行的按钮（下载/取消/重试）。独立于 Qwen3 的几档。
const TAG_SV_PAIR_DL: isize = 960;
/// 设置窗口里泰语模型那一行的按钮（下载 / 重试）。
/// 下拉框再点一次「已经选中的泰语」不会触发 action，失败后靠这个按钮重试。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000），否则会被设备区吞掉。
const TAG_THAI_RETRY: isize = 961;
/// 设置窗口「播报声音」MeloTTS 状态行右边的按钮（下载 / 重试）。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000），否则会被设备区吞掉。
const TAG_MELO_DL: isize = 962;
/// 设置窗口「录音上限」：`+0` 5 分钟，`+1` 10 分钟，`+2` 15 分钟。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000），否则会被设备区吞掉。
const TAG_RECORD_LIMIT_BASE: isize = 970;
const RECORD_LIMIT_KEYS: [Key; 3] = [Key::RecordLimit5, Key::RecordLimit10, Key::RecordLimit15];
/// 「声纹口令」子菜单（PR3）：980 录入 / 981 验证一次 / 982 设置规则 / 983 口令确认开关 / 984 删除声纹。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000），否则会被设备区吞掉。
const TAG_VP_BASE: isize = 980;
const TAG_VP_ENROLL: isize = TAG_VP_BASE;
const TAG_VP_VERIFY: isize = TAG_VP_BASE + 1;
const TAG_VP_RULE: isize = TAG_VP_BASE + 2;
const TAG_VP_CONFIRM: isize = TAG_VP_BASE + 3;
const TAG_VP_DELETE: isize = TAG_VP_BASE + 4;
/// 设置窗口「播报声音」下拉框：`+0` MeloTTS，`+1` VoxCPM2。
/// ⚠️ 必须 < `TAG_DEVICE_BASE`（1000），否则会被设备区吞掉。
const TAG_BRIEFING_TTS_BASE: isize = 990;
/// `+0` 是「系统默认」，`+1..` 对应 `DEVICE_SNAPSHOT` 的下标。
const TAG_DEVICE_BASE: isize = 1000;

const RETENTION_CHOICES: [(u32, Key); 4] = [
    (7, Key::Retention7),
    (30, Key::Retention30),
    (90, Key::Retention90),
    (0, Key::RetentionNever),
];

pub fn set(s: Status) {
    STATUS.store(s as u8, Ordering::Relaxed);
}

/// 正在录音（自更新换包前要先正常停掉）。
#[cfg_attr(feature = "app-store", allow(dead_code))]
pub fn is_recording() -> bool {
    STATUS.load(Ordering::Relaxed) == Status::Recording as u8
}

/// 正在录音或转写（自更新换包前要等它结束）。
#[cfg_attr(feature = "app-store", allow(dead_code))]
pub fn is_busy() -> bool {
    STATUS.load(Ordering::Relaxed) != Status::Idle as u8
}

pub fn set_secs(v: u32) {
    SECS.store(v, Ordering::Relaxed);
}

pub fn set_data_root(p: PathBuf) {
    DATA_ROOT.set(p).ok();
}

/// 菜单栏标题。语言显式传入——只有主线程调用它（0.5s 定时器），
/// 工作线程只更新上面那两个原子量，不碰文案。
/// 有没有一个「正在等你确认」的向外动作。
///
/// 和 `STATUS` 一样是**原子变量**：工作线程在确认流程里改它，
/// 主线程读它画菜单栏，中间不该为这几个字节引一条通道。
static PENDING: AtomicBool = AtomicBool::new(false);

/// 待确认状态变了。**必须让它在菜单栏可见**：
/// 一个「等着你点头、不点头就作废」的动作，如果界面上毫无痕迹，
/// 用户只会觉得「说了没反应」，而其实三秒后它自己作废了。
pub fn set_pending(on: bool) {
    // 只存原子量：标题由主线程那个 0.5s 定时器统一刷新（和 `set` 同一个套路），
    // 工作线程不碰 AppKit。
    PENDING.store(on, Ordering::Relaxed);
}

/// 与 Agent24 断开且停听（B5）。**必须在菜单栏可见**：停听时按键不录，
/// 界面上没痕迹的话用户只会觉得「坏了」。
static HOST_DISCONNECTED: AtomicBool = AtomicBool::new(false);

pub fn set_host_disconnected(on: bool) {
    HOST_DISCONNECTED.store(on, Ordering::Relaxed);
}

/// Qwen3 转写失败、这一轮退回了内置引擎（FU-36）。菜单栏显示 ⚠，Qwen3 下一次成功后熄灭。
/// 只存原子量，标题由主线程 0.5s 定时器统一刷新（与 `PENDING` 同一套路，不引入通知权限）。
static ASR_FALLBACK: AtomicBool = AtomicBool::new(false);

pub fn set_asr_fallback(on: bool) {
    ASR_FALLBACK.store(on, Ordering::Relaxed);
}

#[cfg(test)]
pub fn asr_fallback_active() -> bool {
    ASR_FALLBACK.load(Ordering::Relaxed)
}

/// 有没有活跃的声纹一次性意图（录入 / 验证一次）。意图进行中菜单栏标题加 🔐，
/// 完成或作废后摘掉。和 `PENDING` 一样是原子量：工作线程改、主线程 0.5s 定时器读。
static VP_INTENT: AtomicBool = AtomicBool::new(false);

pub fn set_vp_intent(on: bool) {
    VP_INTENT.store(on, Ordering::Relaxed);
}

/// 声纹模型后台下载中：下载期间「录入声纹」菜单项显示「声纹模型下载中…」且不可点。
static VP_MODEL_DL: AtomicBool = AtomicBool::new(false);

fn title(lang: Lang) -> String {
    let base = match STATUS.load(Ordering::Relaxed) {
        1 => format!("● {}s", SECS.load(Ordering::Relaxed)),
        2 => i18n::t(lang, Key::TitleTranscribing).to_string(),
        _ => "🎙".to_string(),
    };
    // **模式小标记**（jason 2026-09-14）：「后边有个小就行」。
    //
    // 只在**非默认**的对话模式加一个符号——默认状态不该也多背一个字符，
    // 而菜单栏寸土寸金。要是不加这一笔，用户只能靠回忆自己那天点了几下，
    // 或者点开菜单看勾选（那正是 v0.7.0 被抱怨「看不到」的原因）。
    //
    // 放在**后面**而不是前面：前面那个 🎙 表达「我在录音」这件更急的事，
    // 不能因为切模式就把它挤走。
    let cfg_now = config::get();
    let base = match cfg_now.talk_mode {
        config::TalkMode::Conversation => format!("{base}💬"),
        config::TalkMode::InputMethod => base,
    };
    // **翻译标记**：输入法模式下开了翻译才加（`→EN`）。默认状态不多背字符；
    // 对话模式不翻译，所以那里也不显示（标记要如实反映「这一轮会不会翻译」）。
    let base = format!("{base}{}", translate_marker(cfg_now.talk_mode, cfg_now.input_translate));
    // **待确认标记**：比模式标记更急（它有时限），所以放最后、
    // 而且和模式标记用的是不同的符号，一眼能分辨是「等问题」还是「等确认」。
    // **停听标记**：与宿主断开、没回独立模式（B5）。它意味着「按键也不录」，
    // 比模式标记更要紧，所以放在模式标记之后、待确认标记之前。
    let base = if HOST_DISCONNECTED.load(Ordering::Relaxed) {
        format!("{base}🔌")
    } else {
        base
    };
    let base = if ASR_FALLBACK.load(Ordering::Relaxed) {
        format!("{base}⚠")
    } else {
        base
    };
    // **新版本标记**：只在知道有新版时出现（`update.rs`），点开菜单就有「更新到 vX.Y.Z」。
    let base = format!("{base}{}", update_marker(update_available()));
    // **声纹意图标记**：录入 / 验证一次进行中加 🔐，完成或作废后去掉
    // （`voiceprint::session` 在意图状态变化时调 `set_vp_intent`）。
    // 放在最后：它有 5 分钟时限，和待确认一样是「有事在等你」的标志。
    // 口令确认开着时，待确认窗口内也一直显示 🔐（#164 评审 N7）：这段时间说的任何话
    // 都会被当口令截下、不上屏，界面上必须看得出来。
    let pending_now = crate::has_pending() || crate::host::has_awaiting();
    if vp_marker(VP_INTENT.load(Ordering::Relaxed), cfg_now.voiceprint_confirm, pending_now) {
        format!("{}🔐", pending_marked(base))
    } else {
        pending_marked(base)
    }
}

/// 有没有已知的新版本。App Store 版由 App Store 管更新，恒为 false。
fn update_available() -> bool {
    #[cfg(not(feature = "app-store"))]
    {
        crate::update::has_newer()
    }
    #[cfg(feature = "app-store")]
    {
        false
    }
}

/// 菜单栏标题里的新版本标记。纯函数。
fn update_marker(available: bool) -> &'static str {
    if available {
        "⬆"
    } else {
        ""
    }
}

/// 菜单栏要不要挂 🔐：有声纹意图，或「口令确认开着 + 有待确认」。
fn vp_marker(intent_active: bool, confirm_on: bool, pending: bool) -> bool {
    intent_active || (confirm_on && pending)
}

/// 待确认标记（❓）拼到标题尾巴上。
fn pending_marked(base: String) -> String {
    if PENDING.load(Ordering::Relaxed) {
        format!("{base}❓")
    } else {
        base
    }
}

/// 菜单栏标题里的翻译标记。纯函数：只有「输入法模式 + 开了翻译」才非空。
fn translate_marker(mode: config::TalkMode, tr: config::InputTranslate) -> &'static str {
    if mode != config::TalkMode::InputMethod {
        return "";
    }
    match tr {
        config::InputTranslate::Off => "",
        config::InputTranslate::En => "→EN",
        config::InputTranslate::Zh => "→ZH",
        config::InputTranslate::Th => "→TH",
    }
}

define_class!(
    // SAFETY: 超类 NSObject 无子类化要求；本类不实现 Drop。
    #[unsafe(super(objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AgentEarMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(onItem:))]
        fn on_item(&self, sender: &NSMenuItem) {
            handle(sender.tag(), MainThreadMarker::from(self));
        }

        /// 设置窗口里的按钮/勾选框走这个——**跟 `onItem:` 分开**，
        /// 而不是把 `sender` 硬转成 `&NSMenuItem`：`NSButton` 不是
        /// `NSMenuItem`，混用类型是未定义行为的边界，哪怕两边都恰好
        /// 有 `tag()` 这个方法。`NSControl` 是两者共同的父类之一
        /// （按钮/勾选框都继承它），签名写对，`handle()` 复用同一套
        /// tag 分发不用改。
        #[unsafe(method(onControl:))]
        fn on_control(&self, sender: &NSControl) {
            handle(sender.tag(), MainThreadMarker::from(self));
        }

        /// 保留期那个下拉框（`NSPopUpButton`）单独一个方法：它要读的是
        /// `selectedTag()`（当前选中项的 tag），跟按钮/勾选框读自己的
        /// `tag()` 不是一回事，不能共用 `onControl:`。
        #[unsafe(method(onPopup:))]
        fn on_popup(&self, sender: &NSPopUpButton) {
            handle(sender.selectedTag(), MainThreadMarker::from(self));
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}

    unsafe impl NSMenuDelegate for MenuTarget {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            populate(menu, MainThreadMarker::from(self), self);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm);
        unsafe { msg_send![this, init] }
    }
}

/// 建一个菜单项。`tag < 0` 表示纯展示项（不可点）。
fn item(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    title: &str,
    tag: isize,
    checked: bool,
) -> Retained<NSMenuItem> {
    let action: Option<Sel> = if tag >= 0 { Some(sel!(onItem:)) } else { None };
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(""),
        )
    };
    if tag >= 0 {
        it.setTag(tag);
        unsafe { it.setTarget(Some(AsRef::<AnyObject>::as_ref(target))) };
    } else {
        it.setEnabled(false);
    }
    it.setState(if checked {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    it
}

fn submenu(mtm: MainThreadMarker, parent: &NSMenuItem, items: Vec<Retained<NSMenuItem>>) {
    let m = NSMenu::init(NSMenu::alloc(mtm));
    m.setAutoenablesItems(false);
    for i in items {
        m.addItem(&i);
    }
    parent.setSubmenu(Some(&m));
}

/// 清空并重新填充菜单。每次展开前调用。
fn populate(menu: &NSMenu, mtm: MainThreadMarker, target: &MenuTarget) {
    let cfg = config::get();
    let lang = cfg.ui_lang;
    menu.removeAllItems();
    // 关掉自动启用：我们自己用 setEnabled 控制,免得 AppKit 按响应链把
    // 有 target 的项也判成不可用
    menu.setAutoenablesItems(false);

    // —— 录音开关。第一项，因为它是唯一「正在发生的事」——
    // 设置项什么时候点都行，录音停不下来是急事。
    match STATUS.load(Ordering::Relaxed) {
        1 => menu.addItem(&item(
            mtm,
            target,
            &i18n::stop_recording(lang, SECS.load(Ordering::Relaxed)),
            TAG_TOGGLE,
            false,
        )),
        // 转写中不能打断：raw 已提交，此刻再发触发事件只会开一段新录音
        2 => menu.addItem(&item(mtm, target, i18n::t(lang, Key::Transcribing), -1, false)),
        _ => menu.addItem(&item(
            mtm,
            target,
            i18n::t(lang, Key::StartRecording),
            TAG_TOGGLE,
            false,
        )),
    }
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    menu.addItem(&item(
        mtm,
        target,
        &format!("AgentEar {}", env!("CARGO_PKG_VERSION")),
        -1,
        false,
    ));
    // 上一轮「说完→出声」的分段耗时（只读）。本地模型的卖点是快，得让用户随手看得见；
    // 慢在哪一段，比「感觉有点慢」有用得多。没出过声的轮次不显示（见 `timings::menu_line`）。
    if let Some(line) = crate::timings::last().and_then(|t| crate::timings::menu_line(&t, lang)) {
        menu.addItem(&item(mtm, target, &line, -1, false));
    }
    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // —— 模式（输入法 / 对话）——
    //
    // **放在最上面、在触发键之前**：它决定「按一下键会发生什么」，
    // 是这份菜单里唯一改变主行为的开关；触发键只决定「怎么按」。
    //
    // 两个选项都要能看见（radio 式勾选），不要做成一个「对话模式」开关——
    // 单开关的失败形态是用户不知道自己现在**不在**哪个模式里。
    // **标题里带上当前模式**：jason 找不到这个入口，就是因为标题只写「模式」，
    // 而他在找「对话模式」。现在不展开子菜单也能看见自己在哪一档。
    if !MAS {
    let mode_title = format!(
        "{}: {}",
        i18n::t(lang, Key::ModeSection),
        i18n::t(
            lang,
            match cfg.talk_mode {
                config::TalkMode::InputMethod => Key::ModeInputShort,
                config::TalkMode::Conversation => Key::ModeConversationShort,
            }
        )
    );
    let mode_item = item(mtm, target, &mode_title, -1, false);
    mode_item.setEnabled(true);
    submenu(
        mtm,
        &mode_item,
        mode_menu_entries(lang, cfg.talk_mode)
            .into_iter()
            .map(|(title, tag, checked)| item(mtm, target, &title, tag, checked))
            .collect(),
    );
    menu.addItem(&mode_item);
    }


    // —— 输入法输出（原文 / 翻译成英文 / 中文 / 泰语）——
    //
    // 紧跟在模式后面：它是输入法模式的输出属性。点一下立刻生效（每轮现读配置）。
    // 不做条件隐藏：对话模式下它不起作用，但少一项比多一项更容易让人以为功能没了。
    if !MAS {
    let translate_title = format!(
        "{}: {}",
        i18n::t(lang, Key::TranslateSection),
        i18n::t(lang, translate_key(cfg.input_translate))
    );
    let translate_item = item(mtm, target, &translate_title, -1, false);
    translate_item.setEnabled(true);
    submenu(
        mtm,
        &translate_item,
        translate_menu_entries(lang, cfg.input_translate)
            .into_iter()
            .map(|(title, tag, checked)| item(mtm, target, &title, tag, checked))
            .collect(),
    );
    menu.addItem(&translate_item);
    }


    // —— 说话（语系 / 语气 / 音色）——
    //
    // 放在模式后面：先决定「按一下键干什么」，再决定「它怎么说话」。
    // ⚠️ 这三项**只在对话模式有意义**，但**不做条件隐藏**——菜单里少一项比多一项更容易
    // 让人以为「功能没了」（v0.7.0 的「模式」就是这么被投诉的）。
    if !MAS {
    let speech_item = item(mtm, target, i18n::t(lang, Key::SpeechSection), -1, false);
    speech_item.setEnabled(true);
    // **语言**与**方言**分成两栏（jason 2026-09-15）：
    // 「切换男女声音一个菜单，切换方言单独一个菜单」。
    // 两栏写的是同一个 `tts_style`，只是把 12 项按用途切开——
    // 方言是高频低门槛的尝试项，混在语言里会让人找不到。
    let mut speech_sections: Vec<Retained<NSMenuItem>> = Vec::new();
    // 播报默认走 MeloTTS：它不看音色 / 方言 / 语气，只认语速——顶部写明，免得以为菜单坏了。
    if cfg.briefing_tts_engine == config::BriefingEngine::Melo {
        speech_sections.push(item(mtm, target, i18n::t(lang, Key::MeloSpeechNote), -1, false));
    }
    for (section, keys) in [
        (Key::StyleSection, crate::talk::LANGUAGE_STYLES),
        (Key::DialectSection, crate::talk::DIALECT_STYLES),
    ] {
        let sub = item(mtm, target, i18n::t(lang, section), -1, false);
        sub.setEnabled(true);
        submenu(
            mtm,
            &sub,
            keys.iter()
                .filter_map(|k| crate::talk::style_index(k).map(|i| (i, k)))
                .map(|(i, key)| {
                    let opt = crate::talk::STYLE_OPTIONS[i];
                    item(
                        mtm,
                        target,
                        crate::talk::option_label(&opt, lang),
                        TAG_STYLE_BASE + i as isize,
                        cfg.tts_style == opt.0,
                    )
                })
                .collect(),
        );
        speech_sections.push(sub);
        // 选了中文方言 / 台湾腔：正文改写靠按需拉起的 Ornith 9B，状态（下载 / 启动 / 就绪 / 失败）写在「方言」下面。
        if section == Key::DialectSection && crate::dialect_llm::wants_sidecar(&cfg.tts_style) {
            let line = crate::dialect_llm::status_text(lang, &crate::dialect_llm::status());
            speech_sections.push(item(mtm, target, &line, -1, false));
        }
    }
    // 方言档边车只用方言名当 instruct、不拼语气：语气项灰掉并在标题里注明，不再静默无效。
    let tone_ignored = crate::talk::tone_ignored_for_style(&cfg.tts_style);
    let tone_title = if tone_ignored {
        format!("{}{}", i18n::t(lang, Key::ToneSection), i18n::t(lang, Key::ToneIgnoredByDialect))
    } else {
        i18n::t(lang, Key::ToneSection).to_string()
    };
    let tone_item = item(mtm, target, &tone_title, -1, false);
    tone_item.setEnabled(true);
    submenu(
        mtm,
        &tone_item,
        crate::talk::TONE_OPTIONS
            .iter()
            .enumerate()
            .map(|(i, opt)| {
                let it = item(
                    mtm,
                    target,
                    crate::talk::option_label(opt, lang),
                    TAG_TONE_BASE + i as isize,
                    cfg.tts_tone == opt.0,
                );
                if tone_ignored {
                    it.setEnabled(false);
                }
                it
            })
            .collect(),
    );
    let rate_item = item(mtm, target, i18n::t(lang, Key::RateSection), -1, false);
    rate_item.setEnabled(true);
    let current_rate = config::clamp_tts_rate(cfg.tts_rate);
    submenu(
        mtm,
        &rate_item,
        RATE_OPTIONS
            .iter()
            .enumerate()
            .map(|(i, r)| {
                item(
                    mtm,
                    target,
                    &format!("{r:.1}×"),
                    TAG_RATE_BASE + i as isize,
                    (current_rate - r).abs() < 0.01,
                )
            })
            .collect(),
    );
    // 音色：**扫描音色库目录**（用户丢一个自己的 wav+json 进去就能选），
    // 目录里没有时给一项「(无)」——不能给空子菜单，那看起来像坏了。
    let voices = list_voices(&cfg, &store_root());
    // 方言档边车固定用 `DIALECT_VOICE` 克隆（库里有才换）：标题注明，不让「选了男声却是女声」静默发生。
    let voice_fixed = tone_ignored && voices.iter().any(|v| v == crate::talk::DIALECT_VOICE);
    let voice_item = item(
        mtm,
        target,
        &format!(
            "{}: {}{}",
            i18n::t(lang, Key::VoiceSection),
            voices
                .iter()
                .find(|v| Some(v.as_str()) == cfg.tts_voice.as_deref())
                .cloned()
                .unwrap_or_else(|| i18n::t(lang, Key::VoiceDefault).to_string()),
            if voice_fixed { i18n::t(lang, Key::VoiceFixedByDialect) } else { "" }
        ),
        -1,
        false,
    );
    voice_item.setEnabled(true);
    if voices.is_empty() {
        submenu(
            mtm,
            &voice_item,
            vec![item(mtm, target, i18n::t(lang, Key::VoiceNone), -1, false)],
        );
    } else {
        submenu(
            mtm,
            &voice_item,
            voices
                .iter()
                .take(VOICE_TAG_SPAN)
                .enumerate()
                .map(|(i, name)| {
                    item(
                        mtm,
                        target,
                        name,
                        TAG_VOICE_BASE + i as isize,
                        cfg.tts_voice.as_deref() == Some(name.as_str()),
                    )
                })
                .collect(),
        );
    }
    // 顺序：先「说话用什么音色」→ 再「怎么说」（语言/方言/语气）。
    // 音色在最前面，因为那是用户最常改的一项。
    speech_sections.push(tone_item);
    speech_sections.push(rate_item);
    speech_sections.push(voice_item);
    submenu(mtm, &speech_item, speech_sections);
    menu.addItem(&speech_item);
    }


    // —— 触发键 ——
    if !MAS {
    let trigger_item = item(mtm, target, i18n::t(lang, Key::TriggerSection), -1, false);
    trigger_item.setEnabled(true);
    let trusted = crate::hotkey::is_accessibility_trusted();
    submenu(
        mtm,
        &trigger_item,
        vec![
            item(
                mtm,
                target,
                i18n::t(
                    lang,
                    if trusted {
                        Key::TriggerRightCommand
                    } else {
                        Key::TriggerRightCommandNoPerm
                    },
                ),
                TAG_TRIGGER_BASE,
                cfg.trigger == Trigger::RightCommand,
            ),
            item(
                mtm,
                target,
                i18n::t(lang, Key::TriggerCtrlShiftR),
                TAG_TRIGGER_BASE + 1,
                cfg.trigger == Trigger::CtrlShiftR,
            ),
        ],
    );
    menu.addItem(&trigger_item);
    }


    // —— 界面语言 ——
    // 每个选项都用它自己的语言书写（English / 中文 / ไทย）：在看不懂的
    // 界面里，用户要靠认出自己的语言名找回来。
    let lang_item = item(mtm, target, i18n::t(lang, Key::LanguageSection), -1, false);
    lang_item.setEnabled(true);
    submenu(
        mtm,
        &lang_item,
        Lang::ALL
            .iter()
            .enumerate()
            .map(|(i, l)| {
                item(
                    mtm,
                    target,
                    l.endonym(),
                    TAG_UI_LANG_BASE + i as isize,
                    *l == lang,
                )
            })
            .collect(),
    );
    menu.addItem(&lang_item);

    // —— 识别语言 ——
    //
    // 紧挨着界面语言放，但**文案必须让人分清**（i18n 里有一条测试钉着
    // 两个标题不许相同）。泰语那项的标题带下载状态，见 i18n::thai_option。
    let asr_item = item(mtm, target, i18n::t(lang, Key::AsrLangSection), -1, false);
    asr_item.setEnabled(true);
    let thai_state = download::state(&download::THAI);
    submenu(
        mtm,
        &asr_item,
        vec![
            item(
                mtm,
                target,
                i18n::t(lang, Key::AsrLangAuto),
                TAG_ASR_LANG_BASE,
                cfg.asr_lang == AsrLang::Auto,
            ),
            item(
                mtm,
                target,
                &i18n::thai_option(lang, thai_state),
                TAG_ASR_LANG_BASE + 1,
                // **只有模型真的就绪时才显示勾**。配置里写着 Thai 但模型
                // 被删了，勾上就是在骗人——那种状态下一录音就报错。
                cfg.asr_lang == AsrLang::Thai && thai_state == download::State::Ready,
            ),
        ],
    );
    menu.addItem(&asr_item);

    // —— Qwen3-ASR 常驻 ——
    //
    // 放菜单栏而不是设置窗口（jason 2026-09-26）：这是要**拿来对比体验**的开关，
    // 一点即切，切完下一句就是新形态。只有识别引擎是 Qwen3 且模型已装好时可点——
    // 否则开了也没东西可常驻；但**不隐藏**，让人知道有这个选项。
    if !MAS {
    {
        let usable = cfg.asr_backend == crate::engine::AsrBackend::SpeechSwift
            && crate::qwen3::is_ready(cfg.qwen3_model);
        let it = item(
            mtm,
            target,
            i18n::t(lang, Key::Qwen3Resident),
            TAG_QWEN3_RESIDENT,
            cfg.qwen3_resident,
        );
        it.setEnabled(usable);
        menu.addItem(&it);
    }
    }


    // —— 输入设备 ——
    let devices = crate::audio::list_input_devices();
    let default_name = crate::audio::default_input_name().unwrap_or_else(|| "?".into());
    let mut dev_items = vec![item(
        mtm,
        target,
        &i18n::system_default_device(lang, &default_name),
        TAG_DEVICE_BASE,
        cfg.input_device.is_none(),
    )];
    for (i, name) in devices.iter().enumerate() {
        dev_items.push(item(
            mtm,
            target,
            name,
            TAG_DEVICE_BASE + 1 + i as isize,
            cfg.input_device.as_deref() == Some(name.as_str()),
        ));
    }
    *DEVICE_SNAPSHOT.lock().unwrap() = devices;

    let dev_item = item(mtm, target, i18n::t(lang, Key::InputDeviceSection), -1, false);
    dev_item.setEnabled(true);
    submenu(mtm, &dev_item, dev_items);
    menu.addItem(&dev_item);

    // —— 自动上屏 ——
    if !MAS {
    menu.addItem(&item(
        mtm,
        target,
        i18n::t(lang, Key::AutoPaste),
        TAG_AUTO_PASTE,
        cfg.auto_paste,
    ));
    }


    // —— 与 Agent24 断开且停听时：手动回独立模式（B5，P1 遗留）——
    // 只在停听状态出现：平时多一项只是噪音；停听时它是用户唯一的出路。
    if crate::host::state() == crate::host::AttachState::Disconnected {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&item(
            mtm,
            target,
            i18n::t(lang, Key::ResumeStandalone),
            TAG_RESUME_STANDALONE,
            false,
        ));
    }

    // —— 声纹口令（PR3）：录入 / 验证一次 / 设置规则 / 口令确认开关 / 删除 ——
    //
    // 标题带状态（未录入 / 已录入 / ✓确认中）。置灰规则：验证一次缺档案或缺规则时
    // 标题里写原因；口令确认开关同样在缺档案或缺规则时不可点（开了也没法用）。
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    {
        let root = store_root();
        let enrolled = vp_enrolled(&root);
        let vp_item = item(
            mtm,
            target,
            &i18n::vp_section_title(lang, enrolled, cfg.voiceprint_confirm),
            -1,
            false,
        );
        vp_item.setEnabled(true);
        submenu(mtm, &vp_item, voiceprint_menu_entries(mtm, target, lang, &cfg, enrolled));
        menu.addItem(&vp_item);
    }

    // —— 设置…（原生窗口）——
    //
    // 2026-09-23（jason 拍板）：菜单栏越堆越长，「自动上屏」以下那一串
    // （纠错开关/边车状态/保留期/术语表/指令表/数据目录/日志）挪进一个
    // 独立的原生设置窗口，顶层菜单只留「自动上屏」和更急的那几项。
    // 详见 `open_settings_window`。
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&item(
        mtm,
        target,
        i18n::t(lang, Key::OpenSettings),
        TAG_OPEN_SETTINGS,
        false,
    ));

    // —— 自更新（`update.rs`）：有新版时多一项「更新到 vX.Y.Z」，另有「检查更新」随时可点 ——
    #[cfg(not(feature = "app-store"))]
    {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (title, tag) in update_menu_entries(
            lang,
            &crate::update::snapshot(),
            matches!(crate::update::current_capability(), crate::update::Capability::Possible(_)),
        ) {
            menu.addItem(&item(mtm, target, &title, tag, false));
        }
    }

    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&item(mtm, target, i18n::t(lang, Key::Quit), TAG_QUIT, false));
}

/// 自更新菜单的纯内容：`(标题, tag)`，`tag < 0` = 不可点（检查中 / 安装中）。
#[cfg(not(feature = "app-store"))]
fn update_menu_entries(lang: Lang, snap: &crate::update::Snapshot, can_self_update: bool) -> Vec<(String, isize)> {
    use crate::update::Phase as P;
    let mut v = Vec::new();
    if let Some(rel) = &snap.release {
        let tag = if snap.phase == P::Installing { -1 } else { TAG_UPDATE_INSTALL };
        let mut title = i18n::update_install_item(lang, &snap.phase, &rel.version, can_self_update);
        if can_self_update && crate::update::needs_relogin_hint() {
            title.push_str(i18n::update_relogin_hint(lang));
        }
        v.push((title, tag));
    }
    let busy = matches!(snap.phase, P::Checking | P::Installing);
    v.push((
        i18n::update_check_item(lang, &snap.phase, crate::update::current_version()),
        if busy { -1 } else { TAG_UPDATE_CHECK },
    ));
    v
}

/// 自更新的两个菜单项。返回 `false` 表示不是它的。
fn handle_update(tag: isize) -> bool {
    #[cfg(not(feature = "app-store"))]
    {
        match tag {
            TAG_UPDATE_CHECK => {
                log::info!("更新：手动检查");
                crate::update::check_async();
                return true;
            }
            // 不能就地更新时 install_async 自己打开 release 网页
            TAG_UPDATE_INSTALL => {
                crate::update::install_async();
                return true;
            }
            _ => {}
        }
    }
    let _ = tag;
    false
}

/// 模式子菜单的**纯**内容：`(标题, tag, 是否勾选)`。
///
/// 抽出来是为了可测——菜单本身跑在 AppKit 主线程上、点不了，而这里最容易出的错
/// **恰恰是 tag 和模式的对应关系写反**（点「输入法」却切到「对话」），
/// 那种错误靠人眼看一眼菜单是发现不了的（两项都在，勾选也对，就是行为反了）。
///
/// 清单来自 `TalkMode::ALL` 的**顺序**，所以「枚举顺序」和「tag 偏移」是同一份事实。
fn mode_menu_entries(lang: Lang, current: config::TalkMode) -> Vec<(String, isize, bool)> {
    config::TalkMode::ALL
        .iter()
        .enumerate()
        .map(|(i, mode)| {
            let key = match mode {
                config::TalkMode::InputMethod => Key::ModeInputMethod,
                config::TalkMode::Conversation => Key::ModeConversation,
            };
            (
                i18n::t(lang, key).to_string(),
                TAG_MODE_BASE + i as isize,
                current == *mode,
            )
        })
        .collect()
}

/// 从菜单 tag 反推模式。**和 `mode_menu_entries` 共用同一份 `ALL`**，
/// 两边不可能各写一套偏移。
fn mode_for_tag(tag: isize) -> Option<config::TalkMode> {
    let index = tag.checked_sub(TAG_MODE_BASE)?;
    usize::try_from(index)
        .ok()
        .and_then(|i| config::TalkMode::ALL.get(i).copied())
}

/// 有没有录入声纹：档案文件存在就算（菜单展开是主线程，只 stat 不解析——
/// 和术语表那条路同一个理由，别在菜单回调里读盘解析）。
fn vp_enrolled(root: &std::path::Path) -> bool {
    crate::voiceprint::profile::path_of(root).exists()
}

/// 有没有设置口令规则（内容不读不打日志，只看是不是非空）。
fn vp_rule_set(cfg: &config::Config) -> bool {
    cfg.voiceprint_rule.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
}

/// 「声纹口令」子菜单内容。tag < 0 = 纯展示不可点（置灰并写原因）。
fn voiceprint_menu_entries(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    lang: Lang,
    cfg: &config::Config,
    enrolled: bool,
) -> Vec<Retained<NSMenuItem>> {
    let rule_set = vp_rule_set(cfg);
    let mut items = Vec::new();
    // 录入声纹：模型下载中显示「下载中…」且不可点；没装时点它 = 后台先下模型
    if VP_MODEL_DL.load(Ordering::Relaxed) {
        items.push(item(mtm, target, i18n::t(lang, Key::VpModelDownloading), -1, false));
    } else {
        items.push(item(mtm, target, i18n::t(lang, Key::VpEnroll), TAG_VP_ENROLL, false));
    }
    // 验证一次：没录入 / 没规则时置灰并在标题里写原因
    let verify = if !enrolled {
        item(mtm, target, i18n::t(lang, Key::VpVerifyNeedsProfile), -1, false)
    } else if !rule_set {
        item(mtm, target, i18n::t(lang, Key::VpVerifyNeedsRule), -1, false)
    } else {
        item(mtm, target, i18n::t(lang, Key::VpVerifyOnce), TAG_VP_VERIFY, false)
    };
    items.push(verify);
    items.push(item(mtm, target, i18n::t(lang, Key::VpSetRule), TAG_VP_RULE, false));
    // 勾选项：向外动作用口令确认。没录入或没规则时不可点（开了也没法用）
    let toggle = item(mtm, target, i18n::t(lang, Key::VpConfirmToggle), TAG_VP_CONFIRM, cfg.voiceprint_confirm);
    if !enrolled || !rule_set {
        toggle.setEnabled(false);
    }
    items.push(toggle);
    items.push(item(mtm, target, i18n::t(lang, Key::VpDelete), TAG_VP_DELETE, false));
    items
}

/// 点「录入声纹」：模型没装就后台先下（菜单项同时变「下载中…」不可点），
/// 装好才设 Enroll 意图并念提示。模型已装则直接开始录入。
fn voiceprint_enroll_clicked() {
    if crate::voiceprint::model::is_installed() {
        start_enroll_and_listen();
        return;
    }
    if VP_MODEL_DL.swap(true, Ordering::SeqCst) {
        return; // 已经在下了，别开第二条
    }
    log::info!("声纹模型没装，后台开始下载（28 MB）");
    crate::speak_notice(&config::get(), "先下载声纹模型，好了会提示你开始说");
    std::thread::spawn(|| {
        let r = crate::voiceprint::model::fetch_blocking();
        VP_MODEL_DL.store(false, Ordering::SeqCst);
        match r {
            // 用户点的是「录入声纹」：下完直接接着录，不要求再点一次
            Ok(p) => {
                log::info!("声纹模型已装好：{}", p.display());
                start_enroll_and_listen();
            }
            Err(e) => {
                log::error!("声纹模型下载失败: {e:#}");
                crate::speak_notice(&config::get(), "声纹模型下载失败，看日志里的原因");
            }
        }
    });
}

/// 开始录入：设 Enroll 意图，念「开始录入声纹，第一段，请说话」，**念完自动开麦**，说完自动停；
/// 后面几段由守护进程收完一段后接着提示、接着自动开麦（`main.rs::handle_enroll_sample`）。
fn start_enroll_and_listen() {
    let gen = crate::voiceprint::session::start_enroll();
    crate::speak_then_listen(
        &config::get(),
        "开始录入声纹，第一段，请说话",
        crate::voiceprint::automic::Purpose::Enroll { gen, retries: 0 },
    );
}

/// 点「验证一次」：设意图并念「请说口令」，**念完自动开麦**（菜单保证档案和规则都在时才可点）。
fn voiceprint_verify_clicked() {
    let gen = crate::voiceprint::session::start_verify_once();
    crate::speak_then_listen(
        &config::get(),
        "请说口令",
        crate::voiceprint::automic::Purpose::VerifyOnce { gen },
    );
}

/// 点「设置口令规则…」：osascript 弹框收一行（密文输入）。空 = 不改；点取消（退出码非 0）也不改。
/// **规则内容不打日志**，只记「改了 / 没改」和字数。弹框阻塞，必须开线程——
/// 这是 AppKit 主线程，卡住会冻住整个菜单栏。
fn voiceprint_set_rule() {
    std::thread::spawn(|| {
        // 文案里给写法说明；双引号在 AppleScript 字符串里要转义，所以示例用中文引号
        let script = "display dialog \"设置口令规则。写法示例：木头做的物体 + 两位数字；「吃饭」+ 三位数字。留空 = 不修改。\" default answer \"\" with hidden answer";
        let out = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .output();
        let Ok(o) = out else {
            log::error!("弹口令规则输入框失败（osascript 起不来）");
            return;
        };
        if !o.status.success() {
            log::info!("用户取消了设置口令规则，不修改");
            return;
        }
        let stdout = String::from_utf8_lossy(&o.stdout);
        // display dialog 成功时输出形如 `button returned:OK, text returned:…`
        let Some(pos) = stdout.find("text returned:") else {
            log::warn!("osascript 返回里没有 text returned 字段：{stdout:?}");
            return;
        };
        let text = stdout[pos + "text returned:".len()..].trim().to_string();
        if text.is_empty() {
            log::info!("口令规则输入为空，不修改");
            return;
        }
        // 写坏的分段规则（空段、固定词去掉标点后为空）当场拒，别等验证时才发现
        if let Err(e) = crate::voiceprint::template::parse(&text) {
            log::warn!("口令规则写法不对，没有保存: {e:#}");
            crate::speak_notice(&config::get(), "规则写法不对，没有保存，请重新设置");
            return;
        }
        config::update(|c| c.voiceprint_rule = Some(text.clone()));
        // 只记字数，不记内容
        log::info!("口令规则已更新（{} 个字）", text.chars().count());
        crate::speak_notice(&config::get(), "口令规则已保存");
    });
}

/// 点「删除声纹」：删档案，同时把口令确认开关关掉（没档案了开关没意义）。
fn voiceprint_delete() {
    let root = store_root();
    // 删档案与「作废所有录入 / 验证意图」在同一把锁里做（grok 复核 #164）：
    // 已经取走样本、正在算向量的那次录入也作废，不会在删除之后把档案写回去。
    match crate::voiceprint::session::cancel_and(|| crate::voiceprint::profile::delete(&root)) {
        Ok(true) => log::info!("声纹档案已删除"),
        Ok(false) => log::info!("本来就没有声纹档案"),
        Err(e) => {
            log::error!("删除声纹档案失败: {e:#}");
            return;
        }
    }
    config::update(|c| c.voiceprint_confirm = false);
    log::info!("向外动作口令确认已随档案删除一起关闭");
}

fn translate_key(t: config::InputTranslate) -> Key {
    match t {
        config::InputTranslate::Off => Key::TranslateOff,
        config::InputTranslate::En => Key::TranslateEn,
        config::InputTranslate::Zh => Key::TranslateZh,
        config::InputTranslate::Th => Key::TranslateTh,
    }
}

/// 「输入法输出」子菜单的纯内容 `(标题, tag, 是否勾选)`，顺序来自 `InputTranslate::ALL`
/// ——和 `mode_menu_entries` 同一个道理：tag 与取值写反这种错，肉眼看菜单发现不了。
fn translate_menu_entries(lang: Lang, current: config::InputTranslate) -> Vec<(String, isize, bool)> {
    config::InputTranslate::ALL
        .iter()
        .enumerate()
        .map(|(i, t)| {
            (
                i18n::t(lang, translate_key(*t)).to_string(),
                TAG_TRANSLATE_BASE + i as isize,
                current == *t,
            )
        })
        .collect()
}

/// 语速菜单的 tag → 语速。
fn rate_for_tag(tag: isize) -> Option<f32> {
    let index = tag.checked_sub(TAG_RATE_BASE)?;
    usize::try_from(index).ok().and_then(|i| RATE_OPTIONS.get(i).copied())
}

fn translate_for_tag(tag: isize) -> Option<config::InputTranslate> {
    let index = tag.checked_sub(TAG_TRANSLATE_BASE)?;
    usize::try_from(index)
        .ok()
        .and_then(|i| config::InputTranslate::ALL.get(i).copied())
}

/// 切模式。**副作用只有一份实现**，在 `crate::set_mode` 里
/// （写配置 / 掐播放 / 拉起边车）。这里只做「点的是哪一项」的判断。
fn set_talk_mode(mode: config::TalkMode) {
    crate::set_mode(mode);
}

/// 数据目录。菜单里要用它把音色库目录解析成绝对路径。
fn store_root() -> PathBuf {
    let mut root = DATA_ROOT.get().cloned().unwrap_or_default();
    if root.as_os_str().is_empty() {
        root = crate::data_root().unwrap_or_default();
    }
    root
}

/// 音色库目录里的音色名（`<name>.wav`）。
///
/// **直接扫目录**，不在代码里写死清单：用户丢一个自己的 `my.wav` + `my.json` 进去，
/// 重启后菜单里就能选。写死清单等于「支持自定义音色」这句话是假的。
fn list_voices(cfg: &config::Config, root: &std::path::Path) -> Vec<String> {
    let dir = cfg.voices_dir(root);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().map(|x| x == "wav").unwrap_or(false))
                .filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().into_owned()))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// 把界面语言选成泰语时，同时去要泰语识别（模型没装就下载）。
///
/// 英语和中文不连带改识别：同事把界面改回英文之后，泰语识别还留着。
fn ui_choice_also_selects_thai(want: Lang) -> bool {
    want == Lang::Th
}

/// 设置窗口「识别语言」下拉框该停在哪一项。`0` = 自动，`1` = 泰语。
///
/// 模型还没就绪时配置里仍是 Auto——下载的那几分钟里不能让每次录音都去
/// 调一个还没装好的引擎。但用户刚刚点了泰语：下拉框必须停在泰语上，
/// 否则看起来像没选中，进度也写在那一项的标题里。
fn asr_lang_popup_index(asr_lang: AsrLang, state: download::State, wants_thai: bool) -> usize {
    if asr_lang == AsrLang::Thai && state == download::State::Ready {
        return 1;
    }
    if wants_thai && state != download::State::Ready {
        return 1;
    }
    0
}

/// 泰语那一行右边的按钮。下载中和验证中不给「取消」：
/// 泰语下载器没有单独的取消入口，显示一个点了没反应的 Cancel 是假按钮。
fn thai_row_button(lang: Lang, state: download::State) -> Option<&'static str> {
    match state {
        download::State::Downloading(_) | download::State::Verifying | download::State::Ready => {
            None
        }
        other => i18n::qwen3_button(lang, other),
    }
}

/// 菜单和设置窗口共用这一条：选自动，或选泰语。
///
/// 选泰语时模型没装好就**先下载、先不改 `asr_lang`**。下载要几分钟，
/// 期间把识别语言设成泰语的话，每次录音都会失败，而失败只写在日志里。
/// 配置在下载完成并通过加载冒烟之后才提交，见 `on_thai_installed`。
fn choose_recognition(want_thai: bool) {
    if !want_thai {
        // 取消意图和落配置必须在同一把锁里，否则下载线程可能
        // 已经读到了 true、正卡在两步之间，随后把 Thai 写回去。
        let mut intent = THAI_INTENT.lock().unwrap();
        *intent = false;
        config::update(|c| c.asr_lang = AsrLang::Auto);
        drop(intent);
        log::info!("识别语言改为自动（中/英/日/韩/粤，下次录音生效）");
        refresh_thai_settings(config::get().ui_lang);
        return;
    }
    match download::state(&download::THAI) {
        download::State::Ready => {
            config::update(|c| c.asr_lang = AsrLang::Thai);
            log::info!("识别语言改为泰语（下次录音生效）");
        }
        download::State::Downloading(_) | download::State::Verifying => {
            // 再点一次泰语 = 重新表达「下完就切」的意图
            // （用户可能中途点过 Auto 又反悔）
            *THAI_INTENT.lock().unwrap() = true;
            log::info!("泰语模型正在下载/验证中，完成后会自动切过去");
        }
        _ => {
            *THAI_INTENT.lock().unwrap() = true;
            log::info!("开始下载泰语模型（574 MB）");
            download::start(
                &download::THAI,
                crate::asr::verify_thai_model,
                on_thai_installed,
            );
        }
    }
    refresh_thai_settings(config::get().ui_lang);
}

fn handle(tag: isize, mtm: MainThreadMarker) {
    // Qwen3 相关的 tag 先处理：900/950 段落在音色（800 + 下标）的理论范围里。
    if handle_qwen3(tag)
        || handle_a24(tag)
        || handle_sv_pair(tag)
        || handle_thai_retry(tag)
        || handle_briefing_tts(tag)
        || handle_melo_dl(tag)
        || handle_update(tag)
    {
        return;
    }
    // 模式切换单独处理：它的副作用不止改配置（要掐播放、要开关会话）。
    if let Some(mode) = mode_for_tag(tag) {
        set_talk_mode(mode);
        return;
    }
    // 翻译输出：副作用（写配置 / 拉 LLM 边车）只有一份实现，在 `crate::set_input_translate`。
    if let Some(t) = translate_for_tag(tag) {
        crate::set_input_translate(t);
        return;
    }
    // 语速 / 语系 / 语气 / 音色：都只是改配置，下一轮生效（不需要重启任何东西）。
    // 语速先判：它的 tag 落在语气段的空档里。
    if let Some(rate) = rate_for_tag(tag) {
        config::update(|c| c.tts_rate = rate);
        log::info!("语速：{rate:.1}");
        return;
    }
    if let Some(i) = tag.checked_sub(TAG_STYLE_BASE) {
        if let Some(opt) = crate::talk::STYLE_OPTIONS.get(i as usize) {
            // 对话回答的语言跟着切：中文方言 / 台湾腔 → 中文，英语口音 → 英文。
            let talk_lang = crate::talk::talk_lang_for_style(opt.0);
            config::update(|c| {
                c.tts_style = opt.0.to_string();
                if let Some(l) = talk_lang {
                    c.talk_lang = l;
                }
            });
            log::info!("语系：{}（{}）", opt.1, opt.0);
            // 选了方言 → 后台拉起 / 下载 Ornith 9B；切回非方言 → 收掉（见 `crate::dialect_llm`）。
            crate::dialect_llm::reconcile_async();
            return;
        }
    }
    if let Some(i) = tag.checked_sub(TAG_TONE_BASE) {
        if let Some(opt) = crate::talk::TONE_OPTIONS.get(i as usize) {
            config::update(|c| c.tts_tone = opt.0.to_string());
            log::info!("语气：{}（{}）", opt.1, opt.0);
            return;
        }
    }
    if let Some(i) = voice_index_for_tag(tag) {
        let cfg = config::get();
        if let Some(name) = list_voices(&cfg, &store_root()).get(i) {
            let name = name.clone();
            config::update(|c| c.tts_voice = Some(name.clone()));
            log::info!("音色：{name}");
            return;
        }
    }
    match tag {
        TAG_TOGGLE => crate::hotkey::trigger_now(),
        TAG_AUTO_PASTE => {
            let on = !config::get().auto_paste;
            config::update(|c| c.auto_paste = on);
            crate::paste::set_enabled(on && crate::hotkey::is_accessibility_trusted());
            log::info!("自动上屏：{}", if on { "开" } else { "关" });
        }
        TAG_CORRECT_TERMS => {
            let on = !config::get().correct_terms;
            config::update(|c| c.correct_terms = on);
            log::info!("技术术语纠错：{}", if on { "开（下次录音生效）" } else { "关" });
            if on && !crate::correct::service_reachable() {
                log::warn!("  ⚠️ 纠错服务没在跑，先跑 scripts/serve-llm.sh，否则每次录音会白等一次超时");
            }
        }
        TAG_LAUNCH_AT_LOGIN => {
            let on = !config::get().launch_at_login;
            config::update(|c| c.launch_at_login = on);
            log::info!("开机自动启动：{}", if on { "开" } else { "关" });
            // 文件 I/O 没必要卡住点击这一下——设置窗口里其它控件照样能点。
            // `apply()` 自己现读配置（上面这行 `config::update` 已经落盘），
            // 不用把 `on` 带进闭包。
            std::thread::spawn(crate::launch_agent::apply);
        }
        TAG_RECORD_CUE => {
            let on = !config::get().record_cue;
            config::update(|c| c.record_cue = on);
            log::info!("录音提示音：{}", if on { "开" } else { "关" });
            // 打开时当场响一声，让人知道打开的是什么——
            // 比读文案更直接，也顺便确认了这台机器的输出设备能出声。
            if on {
                crate::cue::play(crate::cue::Cue::StartInput);
            }
        }
        TAG_START_SIDECAR => {
            let cfg = config::get();
            let url = cfg.llm_url.clone().unwrap_or_else(|| crate::correct::DEFAULT_URL.to_string());
            let autostart = cfg.llm_autostart;
            let command = cfg.llm_start_command.clone();
            // **后台拉起**：模型要加载几十秒，卡在主线程会冻住整个菜单栏。
            std::thread::spawn(move || {
                log::info!("从菜单拉起边车……");
                if crate::sidecar::ensure_available(&url, autostart, &command) {
                    log::info!("边车已就绪");
                } else {
                    log::error!("边车拉不起来，看日志里的原因");
                }
            });
        }
        TAG_OPEN_COMMANDS => {
            // 同 OpenTerms：这是 AppKit 主线程，**不在这里解析文件**，
            // 只保证它存在、然后交给系统的默认编辑器。
            let Some(root) = DATA_ROOT.get() else {
                log::error!("数据目录未初始化");
                return;
            };
            let path = crate::commands::path_in(root);
            if !path.exists() {
                // 第一次点：把默认表写出来，用户改的就是它
                if let Err(e) = crate::commands::save(root, &crate::commands::default_commands()) {
                    log::error!("写默认指令表失败: {e:#}");
                    return;
                }
            }
            if let Err(e) = std::process::Command::new("/usr/bin/open")
                .arg("-t")
                .arg(&path)
                .spawn()
            {
                log::error!("打开指令表失败: {e}");
            } else {
                log::info!("已打开指令表 {}", path.display());
            }
        }
        TAG_OPEN_TERMS => {
            let Some(root) = DATA_ROOT.get() else {
                log::error!("数据目录未初始化");
                return;
            };
            let path = crate::terms::path_in(root);
            // **不在这里调完整的 `load`。**
            //
            // 这是 AppKit 主线程：`load` 会读整个文件、解析 JSON，
            // 文件缺失时还要写盘并 fsync。慢磁盘或误编辑出的超大文件
            // 会直接冻住菜单和整个界面。
            //
            // 启动时 `main` 已经确保过文件存在，所以常见路径只要一次 stat。
            // 真不存在才补一次——那种情况本来就罕见。
            if !path.exists() {
                log::info!("术语表还不存在，先创建默认表");
                let _ = crate::terms::load(root);
            }
            // 仍然不存在说明创建失败（目录只读、磁盘满……），
            // 这时 `open` 一个不存在的路径只会弹一个看不懂的系统错误框。
            if path.exists() {
                open_path(Some(path));
            } else {
                log::error!("无法创建术语表 {}，不打开", path.display());
            }
        }
        TAG_OPEN_DATA => open_path(DATA_ROOT.get().cloned()),
        TAG_OPEN_LOG => open_path(DATA_ROOT.get().map(|r| r.join("agentear.log"))),
        TAG_OPEN_SETTINGS => open_settings_window(mtm),
        TAG_VP_ENROLL => voiceprint_enroll_clicked(),
        TAG_VP_VERIFY => voiceprint_verify_clicked(),
        TAG_VP_RULE => voiceprint_set_rule(),
        TAG_VP_CONFIRM => {
            let on = !config::get().voiceprint_confirm;
            config::update(|c| c.voiceprint_confirm = on);
            log::info!("向外动作口令确认：{}", if on { "开（下次向外动作要求说口令）" } else { "关" });
        }
        TAG_VP_DELETE => voiceprint_delete(),
        TAG_QUIT => {
            log::info!("从菜单退出");
            // 收拾**我们自己拉起的**边车。不是我们拉起的一律不动——
            // 用户可能自己开着终端跑服务，退出时把它杀了是很难排查的越权。
            crate::sidecar::shutdown();
            crate::talk::shutdown_spawned();
            crate::qwen3::stop_server("退出 AgentEar");
            crate::download::kill_curls();
            NSApplication::sharedApplication(mtm).terminate(None);
        }
        t if (TAG_TRIGGER_BASE..TAG_TRIGGER_BASE + 2).contains(&t) => {
            let want = if t == TAG_TRIGGER_BASE {
                Trigger::RightCommand
            } else {
                Trigger::CtrlShiftR
            };
            if want == config::get().trigger {
                return;
            }
            config::update(|c| c.trigger = want);
            // CGEventTap 挂在一个跑 CFRunLoop 的线程上，运行时换不掉，
            // 只能重启进程。这是整个菜单里唯一需要重启的一项。
            log::info!("触发键改为 {} → 重启生效", want.label());
            crate::restart_self();
        }
        t if (TAG_RETENTION_BASE..TAG_RETENTION_BASE + RETENTION_CHOICES.len() as isize)
            .contains(&t) =>
        {
            let (days, _) = RETENTION_CHOICES[(t - TAG_RETENTION_BASE) as usize];
            config::update(|c| c.retention_days = days);
            log::info!("原始音频保留期改为 {days} 天（0 = 永不清理）");
        }
        t if (TAG_RECORD_LIMIT_BASE
            ..TAG_RECORD_LIMIT_BASE + crate::asr::RECORD_LIMIT_SECS.len() as isize)
            .contains(&t) =>
        {
            let secs = crate::asr::RECORD_LIMIT_SECS[(t - TAG_RECORD_LIMIT_BASE) as usize];
            config::update(|c| c.record_limit_secs = secs);
            log::info!("录音上限改为 {secs} 秒（下一轮录音生效）");
        }
        t if (TAG_UI_LANG_BASE..TAG_UI_LANG_BASE + Lang::ALL.len() as isize).contains(&t) => {
            let want = Lang::ALL[(t - TAG_UI_LANG_BASE) as usize];
            config::update(|c| c.ui_lang = want);
            // 不需要重启：菜单每次展开都走 menuNeedsUpdate: 重建，
            // 菜单栏标题由 0.5s 定时器刷新。设置窗口也由那个定时器整页重画
            // （不能在这次点击的回调里拆掉正在发 action 的下拉框）。
            // **当前这个已经打开的菜单不会原地重绘**——点完它就关了。
            log::info!("界面语言改为 {}（下次展开菜单生效）", want.endonym());
            // 泰语同事在英语界面里点「ไทย」：模型没装就马上下，装好再切识别。
            // 改回英文或中文不连带改识别。
            if ui_choice_also_selects_thai(want) {
                choose_recognition(true);
            }
        }
        TAG_ASR_LANG_BASE => choose_recognition(false),
        t if t == TAG_ASR_LANG_BASE + 1 => choose_recognition(true),
        t if t >= TAG_DEVICE_BASE => {
            let idx = (t - TAG_DEVICE_BASE) as usize;
            let chosen = if idx == 0 {
                None
            } else {
                DEVICE_SNAPSHOT.lock().unwrap().get(idx - 1).cloned()
            };
            log::info!(
                "输入设备改为 {}（下次录音生效）",
                chosen.as_deref().unwrap_or("系统默认")
            );
            config::update(|c| c.input_device = chosen);
        }
        other => log::warn!("未知菜单项 tag={other}"),
    }
}

/// 处理 Qwen3 相关的 tag。返回 `false` 表示不是它的。
fn handle_qwen3(tag: isize) -> bool {
    use crate::qwen3;
    if tag == TAG_QWEN3_RESIDENT {
        let cfg = config::get();
        let on = !cfg.qwen3_resident;
        config::update(|c| c.qwen3_resident = on);
        log::info!("Qwen3-ASR 常驻：{}（立即生效）", if on { "开" } else { "关" });
        if on {
            if cfg.asr_backend == crate::engine::AsrBackend::SpeechSwift && qwen3::is_ready(cfg.qwen3_model) {
                qwen3::warm_async(cfg.qwen3_model);
            }
        } else {
            // 放到后台：停服务最多等 2 s，别卡住菜单
            std::thread::spawn(|| qwen3::stop_server("常驻开关已关"));
        }
        return true;
    }
    if tag == TAG_ASR_ENGINE_BASE {
        *QWEN3_INTENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // 用户自己选了 SenseVoice：升级空档的后台恢复不该在这之后又把引擎换回去，
        // 磁盘上的恢复标记也要一起清（PR #106 评审第 3 轮阻塞项）。
        abandon_qwen3_recovery();
        config::update(|c| c.asr_backend = crate::engine::AsrBackend::Builtin);
        log::info!("识别引擎改为 SenseVoice（随包，下次录音生效）");
        std::thread::spawn(|| qwen3::stop_server("识别引擎换回 SenseVoice"));
        return true;
    }
    if let Some(m) = qwen3_model_for_tag(tag, TAG_ASR_ENGINE_BASE + 1) {
        let mut intent = QWEN3_INTENT.lock().unwrap_or_else(|e| e.into_inner());
        // 同上：用户自己在下拉框里选了一档，这是用户的新选择，不是升级后台恢复
        // ——哪怕选的是「还没装好、要先下载」的那一档，也不该让一个指向别的模型
        // 的旧恢复标记继续留着（PR #106 评审第 3 轮阻塞项）。
        abandon_qwen3_recovery();
        if qwen3::is_ready(m) {
            *intent = None;
            drop(intent);
            switch_to_qwen3(m);
        } else {
            // **不在这里改配置**（同泰语）：下载要几分钟，期间把引擎设成一个
            // 还没装好的后端，每次录音都会失败。装好并通过冒烟后才切。
            *intent = Some(m);
            drop(intent);
            log::info!("开始下载 {}，装好后自动切过去", m.label());
            qwen3::start(m, on_qwen3_installed);
        }
        return true;
    }
    if let Some(m) = qwen3_model_for_tag(tag, TAG_QWEN3_DL_BASE) {
        match qwen3::state(m) {
            download::State::Downloading(_) => qwen3::cancel(m),
            download::State::Verifying | download::State::Ready => {}
            // 只下载，不切引擎——「先下好备着」和「现在就用它」是两件事
            _ => qwen3::start(m, on_qwen3_installed),
        }
        return true;
    }
    false
}

/// 设置窗口泰语模型那一行的「下载 / 重试」。和识别语言里点泰语是同一条路。
fn handle_thai_retry(tag: isize) -> bool {
    if tag != TAG_THAI_RETRY {
        return false;
    }
    choose_recognition(true);
    true
}

/// SenseVoice+VAD 下载组这一行的按钮。没有引擎可切，只管下载本身。
fn handle_sv_pair(tag: isize) -> bool {
    if tag != TAG_SV_PAIR_DL {
        return false;
    }
    match crate::builtin_download::state() {
        download::State::Downloading(_) => crate::builtin_download::cancel(),
        download::State::Verifying | download::State::Ready => {}
        _ => {
            log::info!("开始下载 SenseVoice+VAD（约 256 MB）");
            crate::builtin_download::start(|| {});
        }
    }
    true
}

/// tag → 播报声音引擎。纯函数，测试钉住（tag 反推错了就会写错配置）。
fn briefing_engine_for_tag(tag: isize) -> Option<config::BriefingEngine> {
    use config::BriefingEngine as B;
    match tag - TAG_BRIEFING_TTS_BASE {
        0 => Some(B::Melo),
        1 => Some(B::VoxCpm2),
        _ => None,
    }
}

/// 播报引擎 → 下拉框下标。纯函数，测试钉住。
fn briefing_popup_index(engine: config::BriefingEngine) -> usize {
    use config::BriefingEngine as B;
    match engine {
        B::Melo => 0,
        B::VoxCpm2 => 1,
    }
}

/// 设置窗口「播报声音」下拉框：选择**立刻写配置**（不等下载）；
/// 选了 MeloTTS 且本机没装就调 `melo::fetch_async()` 开始后台下载——
/// 下载期间播报自动退回 VoxCPM2 是引擎那边的行为，UI 只负责显示状态。
fn handle_briefing_tts(tag: isize) -> bool {
    let Some(engine) = briefing_engine_for_tag(tag) else {
        return false;
    };
    let is_melo = matches!(engine, config::BriefingEngine::Melo);
    config::update(|c| c.briefing_tts_engine = engine);
    log::info!("播报声音改为 {engine:?}（下次播报生效）");
    if is_melo && !crate::melo::installed() {
        log::info!("MeloTTS 未安装，开始后台下载（约 200 MB）");
        crate::melo::fetch_async();
    }
    refresh_briefing_row(config::get().ui_lang);
    true
}

/// 「播报声音」MeloTTS 状态行右边的按钮（下载 / 重试）：只管发起下载，
/// `melo::fetch_async` 内部会去重（已在下载 / 已装好都不会起第二个线程）。
fn handle_melo_dl(tag: isize) -> bool {
    if tag != TAG_MELO_DL {
        return false;
    }
    log::info!("设置窗口：手动开始下载 MeloTTS（约 200 MB）");
    crate::melo::fetch_async();
    refresh_briefing_row(config::get().ui_lang);
    true
}

/// tag → 音色下标。只认 `800..900`，别的区间（900 引擎 / 950 下载 / 1000 设备）一律不是音色。
fn voice_index_for_tag(tag: isize) -> Option<usize> {
    (TAG_VOICE_BASE..TAG_VOICE_BASE + VOICE_TAG_SPAN as isize)
        .contains(&tag)
        .then(|| (tag - TAG_VOICE_BASE) as usize)
}

/// `base + 下标` → 模型。纯函数，测试钉住（tag 反推错了就会下错 / 切错模型）。
fn qwen3_model_for_tag(tag: isize, base: isize) -> Option<crate::qwen3::Qwen3Model> {
    let i = tag.checked_sub(base)?;
    usize::try_from(i).ok().and_then(|i| crate::qwen3::Qwen3Model::ALL.get(i).copied())
}

fn open_path(p: Option<PathBuf>) {
    let Some(p) = p else {
        log::error!("数据目录未初始化");
        return;
    };
    if let Err(e) = std::process::Command::new("/usr/bin/open").arg(&p).spawn() {
        log::error!("打开 {} 失败: {e}", p.display());
    }
}

// —— 设置窗口 ——
//
// **一个进程只留一个设置窗口**：`thread_local!` 存着上次建好的那个，
// 再点「设置…」就直接把它调到前台、重建内容（读最新配置），不会一点
// 一个、点几次就叠出一摞重复窗口。用 `thread_local!` 而不是 `static`
// 是因为 `Retained<NSWindow>` 这类 `MainThreadOnly` 类型本来就不是
// `Send`/`Sync`——`thread_local!` 不要求这个，`static` 要求。反正这个
// 值只会在主线程被摸到（`MainThreadMarker` 保证），跟线程本地存储的
// 语义正合适。
/// 设置窗口「播报声音」那一行的控件：下拉框、状态文字、下载/重试按钮。
type BriefingRow = (Retained<NSPopUpButton>, Retained<NSTextField>, Retained<NSButton>);

thread_local! {
    static SETTINGS_WINDOW: std::cell::RefCell<Option<Retained<NSWindow>>> =
        const { std::cell::RefCell::new(None) };
    /// 菜单栏那份 `MenuTarget` 的一份拷贝（`Retained` 只是加了个引用计数，
    /// 不是深拷贝）。设置窗口的控件要挂 target 时从这里取，**不新建一个**
    /// ——分发逻辑全在自由函数 `handle()` 里，target 只是 selector 落点，
    /// 多一个实例没有任何意义，只会多一份要管的生命周期。
    /// 在 `install()` 里、菜单栏那份建好的同一刻写入。
    static CURRENT_TARGET: std::cell::RefCell<Option<Retained<MenuTarget>>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口里 Qwen3 那几个要**活刷新**的控件（下载进度每 0.5 s 变一次，
    /// 不能只在打开窗口时画一次）。由菜单栏的 0.5 s 定时器调 `refresh_qwen3_rows`。
    static QWEN3_ROWS: std::cell::RefCell<Option<Qwen3Rows>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口里 Agent24 那一行（状态 + 连接/断开按钮），同样由 0.5 s 定时器活刷新。
    static A24_ROW: std::cell::RefCell<Option<(Retained<NSTextField>, Retained<NSButton>)>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口里 SenseVoice+VAD 下载组那一行，同样由 0.5 s 定时器活刷新。
    static SV_ROW: std::cell::RefCell<Option<(Retained<NSTextField>, Retained<NSButton>)>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口「识别语言」下拉框。下载百分比写在泰语那一项的标题上，要活刷新。
    static ASR_LANG_POPUP: std::cell::RefCell<Option<Retained<NSPopUpButton>>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口里泰语模型那一行（状态 + 下载/重试）。
    static THAI_ROW: std::cell::RefCell<Option<(Retained<NSTextField>, Retained<NSButton>)>> =
        const { std::cell::RefCell::new(None) };
    /// 设置窗口「播报声音」那一行（下拉框 + MeloTTS 安装状态 + 下载/重试按钮），同样由 0.5 s 定时器活刷新。
    static BRIEFING_ROW: std::cell::RefCell<Option<BriefingRow>> =
        const { std::cell::RefCell::new(None) };
    /// 这次设置窗口内容是用哪种界面语言画的。和配置不一致时整页重画。
    static SETTINGS_BUILT_LANG: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// 配对 / 撤销正在后台跑（代跑 CLI 可能要几秒，不能卡主线程）。
static A24_BUSY: AtomicBool = AtomicBool::new(false);

/// 持有期间 `flag` 为 true，**drop 时（含 panic 展开）一定复位为 false**。
///
/// 为什么要 guard 而不是在闭包末尾手写 `store(false)`：后台线程里 `pair()`/`revoke()`
/// 一旦 panic，末尾那一行就不会执行，`A24_BUSY` 永久卡在 true，设置窗口的
/// 「连接 / 断开」按钮从此灰掉直到重启（#97 评审）。
struct BusyGuard(&'static AtomicBool);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 抢占 `flag` 并在后台线程里跑 `job`；已经在跑时返回 `None`（什么都不做）。
/// 不论 `job` 正常返回还是 panic，`flag` 都会在线程结束前复位。
fn spawn_busy<F>(flag: &'static AtomicBool, job: F) -> Option<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    if flag.swap(true, Ordering::SeqCst) {
        return None;
    }
    Some(std::thread::spawn(move || {
        let _guard = BusyGuard(flag);
        job();
    }))
}

/// 刷新设置窗口里 Agent24 那一行。
fn refresh_a24_row(lang: Lang) {
    A24_ROW.with(|r| {
        let r = r.borrow();
        let Some((label, button)) = r.as_ref() else { return };
        let st = crate::a3::status();
        label.setStringValue(&NSString::from_str(i18n::agent24_status(lang, &st)));
        let paired = config::get().agent24_socket_path.is_some();
        // 停止重连（配对失效 / 被停用 / 需确认）时给「连接」：重新配对即手动重连（A3 §5.6）。
        let needs_action = matches!(st, crate::a3::LinkStatus::NeedsAction(_));
        let (text, tag) = if paired && !needs_action {
            (i18n::t(lang, Key::Agent24Disconnect), TAG_A24_UNPAIR)
        } else {
            (i18n::t(lang, Key::Agent24Connect), TAG_A24_PAIR)
        };
        button.setTitle(&NSString::from_str(text));
        button.setTag(tag);
        button.setEnabled(!A24_BUSY.load(Ordering::SeqCst));
    });
}

/// 点「连接 / 断开 Agent24」：在后台线程代跑 CLI，结果靠定时器刷新到界面上。
fn handle_a24(tag: isize) -> bool {
    match tag {
        TAG_A24_PAIR | TAG_A24_UNPAIR => {
            let root = store_root();
            // 已经在跑就什么都不做（按钮本来也是灰的）；返回的句柄不 join。
            let _ = spawn_busy(&A24_BUSY, move || {
                if tag == TAG_A24_PAIR {
                    match crate::a3_pair::pair(&root) {
                        Ok(()) => {}
                        Err(crate::a3_pair::AddError::NeedsHostConfirm) => {
                            crate::a3::set_status(crate::a3::LinkStatus::NeedsAction(
                                crate::a3::StopReason::ConfirmOnHost,
                            ));
                        }
                        Err(crate::a3_pair::AddError::Failed(e)) => {
                            log::error!("与 Agent24 配对失败：{e}");
                            crate::a3::set_status(crate::a3::LinkStatus::NeedsAction(
                                crate::a3::StopReason::Repair,
                            ));
                        }
                    }
                } else if let Err(e) = crate::a3_pair::revoke(&root) {
                    log::warn!("{e:#}");
                }
            });
            true
        }
        TAG_RESUME_STANDALONE => {
            crate::host::resume_standalone();
            if crate::a3::status() == crate::a3::LinkStatus::DisconnectedStopped {
                crate::a3::set_status(crate::a3::LinkStatus::DisconnectedStandalone);
            }
            log::info!("用户手动恢复独立模式");
            true
        }
        _ => false,
    }
}

struct Qwen3Rows {
    popup: Retained<NSPopUpButton>,
    rows: Vec<(Retained<NSTextField>, Retained<NSButton>)>,
}

/// 下半区两列并排之后，半宽按钮要放下英文
/// "Edit Term List (applies next recording)"（约 230pt）再加按钮边。
/// Qwen3 进度行（「下载中 34%（840 / 2468 MB）」+ 按钮）在这个宽度里仍然放得下。
const SETTINGS_WIDTH: f64 = 620.0;
/// 录音上限这一行的标题列。比普通标题宽，用来放下
/// "Recording limit (default 5 min)" 和泰文「จำกัดเวลาอัด (ค่าเริ่มต้น 5 นาที)」。
const RECORD_LIMIT_CAPTION_W: f64 = 300.0;
/// 设置窗口左侧标题列。要放下英文 "Recognition Language" 和泰文「ภาษาที่ใช้ถอดความ」。
const SETTINGS_CAPTION_W: f64 = 230.0;
/// 下半区两列之间的缝。两列加起来不到整行，避免标题画进旁边的下拉框。
const COL_GAP: f64 = 12.0;
const ROW_H: f64 = 26.0;
const ROW_GAP: f64 = 12.0;
const MARGIN: f64 = 20.0;

/// 下半区第 `col` 列（0 左，1 右）的原点与宽度。两列等宽，大约各占整行的一半，互不重叠。
fn settings_column(col: u8) -> (f64, f64) {
    let w = (SETTINGS_WIDTH - 2.0 * MARGIN - COL_GAP) / 2.0;
    let x = MARGIN + f64::from(col) * (w + COL_GAP);
    (x, w)
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn checkbox(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    title: &str,
    tag: isize,
    checked: bool,
    y: f64,
) -> Retained<NSButton> {
    let b = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str(title),
            Some(AsRef::<AnyObject>::as_ref(target)),
            Some(sel!(onControl:)),
            mtm,
        )
    };
    b.setFrame(rect(MARGIN, y, SETTINGS_WIDTH - 2.0 * MARGIN, ROW_H));
    b.setTag(tag);
    b.setState(if checked { NSControlStateValueOn } else { NSControlStateValueOff });
    b
}

fn action_button(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    title: &str,
    tag: isize,
    y: f64,
) -> Retained<NSButton> {
    let b = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(AsRef::<AnyObject>::as_ref(target)),
            Some(sel!(onControl:)),
            mtm,
        )
    };
    b.setFrame(rect(MARGIN, y, SETTINGS_WIDTH - 2.0 * MARGIN, ROW_H));
    b.setTag(tag);
    b
}

/// 下拉框左边的短标题。宽度收住，避免画到下拉框底下。
fn settings_caption(mtm: MainThreadMarker, text: &str, y: f64) -> Retained<NSTextField> {
    let f = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    f.setFrame(rect(MARGIN, y, SETTINGS_CAPTION_W - 8.0, ROW_H));
    f
}

/// 半宽列上的标题。框定在本列里，不画进旁边那一列。
fn column_caption(
    mtm: MainThreadMarker,
    text: &str,
    x: f64,
    y: f64,
    w: f64,
) -> Retained<NSTextField> {
    let f = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    f.setFrame(rect(x, y, w, ROW_H));
    f
}

fn wire_popup(popup: &NSPopUpButton, target: &MenuTarget) {
    unsafe {
        popup.setTarget(Some(AsRef::<AnyObject>::as_ref(target)));
        popup.setAction(Some(sel!(onPopup:)));
    }
}

fn popup_on_row(mtm: MainThreadMarker, y: f64) -> Retained<NSPopUpButton> {
    let x = MARGIN + SETTINGS_CAPTION_W;
    NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        rect(x, y, SETTINGS_WIDTH - MARGIN - x, ROW_H),
        false,
    )
}

fn empty_menu_item(mtm: MainThreadMarker, tag: isize) -> Retained<NSMenuItem> {
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(""),
            None,
            &NSString::from_str(""),
        )
    };
    it.setTag(tag);
    it
}

/// 界面语言。选项永远用各自的语言名（English / 中文 / ไทย）。
fn ui_lang_popup(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    lang: Lang,
    y: f64,
) -> Retained<NSPopUpButton> {
    let popup = popup_on_row(mtm, y);
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    for (i, l) in Lang::ALL.iter().enumerate() {
        let it = empty_menu_item(mtm, TAG_UI_LANG_BASE + i as isize);
        it.setTitle(&NSString::from_str(l.endonym()));
        menu.addItem(&it);
    }
    popup.setMenu(Some(&menu));
    wire_popup(&popup, target);
    let idx = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
    popup.selectItemAtIndex(idx as isize);
    popup
}

/// 识别语言。标题由 `refresh_thai_settings` 填，因为泰语那一项带着下载进度。
fn asr_lang_popup(mtm: MainThreadMarker, target: &MenuTarget, y: f64) -> Retained<NSPopUpButton> {
    let popup = popup_on_row(mtm, y);
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    menu.addItem(&empty_menu_item(mtm, TAG_ASR_LANG_BASE));
    menu.addItem(&empty_menu_item(mtm, TAG_ASR_LANG_BASE + 1));
    popup.setMenu(Some(&menu));
    wire_popup(&popup, target);
    popup
}

fn info_label(mtm: MainThreadMarker, text: &str, y: f64) -> Retained<NSTextField> {
    let f = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    f.setFrame(rect(MARGIN + 18.0, y, SETTINGS_WIDTH - 2.0 * MARGIN - 18.0, ROW_H));
    f
}

/// 保留期下拉框。**内部菜单项不挂 target/action**——只有 `NSPopUpButton`
/// 自己那一份 target/action 会触发（挂在弹出的那些 `NSMenuItem` 上会跟
/// 外层重复触发，行为对不上）。选中哪项靠 `onPopup:` 读 `selectedTag()`。
fn retention_popup(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    lang: Lang,
    current_days: u32,
    x: f64,
    y: f64,
    w: f64,
) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        rect(x, y, w, ROW_H),
        false,
    );
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    for (i, (days, key)) in RETENTION_CHOICES.iter().enumerate() {
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(i18n::t(lang, *key)),
                None,
                &NSString::from_str(""),
            )
        };
        it.setTag(TAG_RETENTION_BASE + i as isize);
        menu.addItem(&it);
        let _ = days;
    }
    popup.setMenu(Some(&menu));
    unsafe {
        popup.setTarget(Some(AsRef::<AnyObject>::as_ref(target)));
        popup.setAction(Some(sel!(onPopup:)));
    }
    if let Some(i) = RETENTION_CHOICES.iter().position(|(d, _)| *d == current_days) {
        popup.selectItemAtIndex(i as isize);
    }
    popup
}

/// 录音上限。标题在左，下拉框从更宽的标题列右边开始，避免英文
/// "Recording limit (default 5 min)" 画进选项里。
fn record_limit_popup(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    lang: Lang,
    current_secs: u32,
    y: f64,
) -> Retained<NSPopUpButton> {
    let x = MARGIN + RECORD_LIMIT_CAPTION_W;
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        rect(x, y, SETTINGS_WIDTH - MARGIN - x, ROW_H),
        false,
    );
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    for (i, key) in RECORD_LIMIT_KEYS.iter().enumerate() {
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(i18n::t(lang, *key)),
                None,
                &NSString::from_str(""),
            )
        };
        it.setTag(TAG_RECORD_LIMIT_BASE + i as isize);
        menu.addItem(&it);
    }
    popup.setMenu(Some(&menu));
    wire_popup(&popup, target);
    let idx = crate::asr::RECORD_LIMIT_SECS
        .iter()
        .position(|s| *s == current_secs)
        .unwrap_or(0);
    popup.selectItemAtIndex(idx as isize);
    popup
}

/// 弹出（或调到前台）设置窗口。**每次都重建内容**——跟菜单
/// `menuNeedsUpdate:` 同一个做法：设置窗口不常开，重建的成本远低于
/// 维护一份「点开后还要不要跟着配置活刷新」的状态。
fn open_settings_window(mtm: MainThreadMarker) {
    let cfg = config::get();
    let lang = cfg.ui_lang;

    let window = SETTINGS_WINDOW.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(w) = slot.as_ref() {
            return w.clone();
        }
        let w = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, SETTINGS_WIDTH, 1.0),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { w.setReleasedWhenClosed(false) }; // 关窗口不能把它释放掉，下次还要用同一个实例
        *slot = Some(w.clone());
        w
    });
    window.setTitle(&NSString::from_str(i18n::t(lang, Key::SettingsTitle)));

    build_settings_content(mtm, &window, &cfg, lang);

    window.center();
    window.makeKeyAndOrderFront(None);
    // 打开时不要把第一项下拉框画成焦点环，否则看起来像停在「界面语言」上。
    let _ = window.makeFirstResponder(None);
    // ⚠️ **不能用 `NSApplication::activate()`**：那是 macOS 14+ 才有的方法，
    // `Info.plist` 的 `LSMinimumSystemVersion` 写的是 11.0——真在老系统上
    // 跑会是「unrecognized selector」直接崩溃（codex 复查抓到的）。
    // `activateIgnoringOtherApps:` 虽然标了 deprecated，但从 10.0 就有，
    // 兼容面覆盖到 11.0——**这里正确性优先于消掉一条 deprecation 警告**。
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

fn build_settings_content(
    mtm: MainThreadMarker,
    window: &NSWindow,
    cfg: &config::Config,
    lang: Lang,
) {
    // 这里拿到的 target 必须是菜单栏那份 `MenuTarget`，不能新建一个——
    // 新建的话点按钮时 `on_control`/`on_popup` 是活的，但它读的全局状态
    // （`DATA_ROOT` 等）没问题，问题在**多一个 target 实例本身没有意义**：
    // 所有分发逻辑都在自由函数 `handle()` 里，target 只是个 selector 落点。
    // 所以从菜单栏拿现成的那份。
    let target = CURRENT_TARGET.with(|t| t.borrow().clone()).expect("菜单栏必须先装好");

    let reachable = crate::sidecar::is_ready();
    let correct_key = if reachable { Key::CorrectTerms } else { Key::CorrectTermsOffline };
    // 和 `populate()` 里菜单那份完全同一套判据（codex 复查抓到：这里原来
    // 全部渲染成不可点的 `NSTextField`，`TAG_START_SIDECAR` 变成了死代码，
    // 但文案还留着"点击拉起"，跟按钮那种一样，不点开源码看不出区别）。
    let sidecar_line: Option<(String, isize)> = if cfg.correct_terms {
        let (key, tag) = match crate::sidecar::health() {
            crate::sidecar::Health::Up => (Key::SidecarUp, -1),
            crate::sidecar::Health::WrongService => (Key::SidecarWrongService, -1),
            crate::sidecar::Health::Down => {
                if cfg.llm_autostart && !cfg.llm_start_command.is_empty() {
                    (Key::SidecarDown, TAG_START_SIDECAR)
                } else {
                    (Key::SidecarDown, -1)
                }
            }
        };
        Some((i18n::t(lang, key).to_string(), tag))
    } else {
        None
    };

    // 行数必须和下面 `next_row()` 的次数一致。少算一行，最底下的按钮会被裁出窗口
    // （SenseVoice 那一行加进来时就少算过一次）。
    let rows = settings_row_count();
    let content_h = MARGIN * 2.0 + rows as f64 * ROW_H + (rows - 1) as f64 * ROW_GAP;
    window.setContentSize(NSSize::new(SETTINGS_WIDTH, content_h));

    let content = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, SETTINGS_WIDTH, content_h));

    let mut y = content_h - MARGIN - ROW_H;
    let mut next_row = || {
        let cur = y;
        y -= ROW_H + ROW_GAP;
        cur
    };

    SETTINGS_BUILT_LANG.set(Some(lang));

    {
        // 界面语言放最上面：新安装默认 English，泰语同事认自己的语言名「ไทย」。
        // 点「ไทย」会顺手开始下泰语模型（见 `ui_choice_also_selects_thai`）。
        let row_y = next_row();
        content.addSubview(&settings_caption(
            mtm,
            i18n::t(lang, Key::LanguageSection),
            row_y,
        ));
        content.addSubview(&ui_lang_popup(mtm, &target, lang, row_y));
    }
    if !MAS {
    {
        let row_y = next_row();
        content.addSubview(&settings_caption(
            mtm,
            i18n::t(lang, Key::AsrLangSection),
            row_y,
        ));
        let popup = asr_lang_popup(mtm, &target, row_y);
        content.addSubview(&popup);
        ASR_LANG_POPUP.with(|p| *p.borrow_mut() = Some(popup));
    }
    {
        let row_y = next_row();
        let label = info_label(mtm, "", row_y);
        label.setFrame(rect(
            MARGIN + 18.0,
            row_y,
            SETTINGS_WIDTH - 2.0 * MARGIN - 18.0 - 110.0,
            ROW_H,
        ));
        let b = action_button(mtm, &target, "", TAG_THAI_RETRY, row_y);
        b.setFrame(rect(SETTINGS_WIDTH - MARGIN - 104.0, row_y, 104.0, ROW_H));
        content.addSubview(&label);
        content.addSubview(&b);
        THAI_ROW.with(|r| *r.borrow_mut() = Some((label, b)));
        refresh_thai_settings(lang);
    }
    }


    if !MAS {
    content.addSubview(&checkbox(
        mtm,
        &target,
        i18n::t(lang, Key::LaunchAtLogin),
        TAG_LAUNCH_AT_LOGIN,
        cfg.launch_at_login,
        next_row(),
    ));
    }

    content.addSubview(&checkbox(
        mtm,
        &target,
        i18n::t(lang, Key::RecordCue),
        TAG_RECORD_CUE,
        cfg.record_cue,
        next_row(),
    ));
    {
        let row_y = next_row();
        let caption = NSTextField::labelWithString(
            &NSString::from_str(i18n::t(lang, Key::RecordLimitSection)),
            mtm,
        );
        caption.setFrame(rect(MARGIN, row_y, RECORD_LIMIT_CAPTION_W - 8.0, ROW_H));
        content.addSubview(&caption);
        content.addSubview(&record_limit_popup(
            mtm,
            &target,
            lang,
            cfg.record_limit_secs,
            row_y,
        ));
    }
    if !MAS {
    content.addSubview(&checkbox(
        mtm,
        &target,
        i18n::t(lang, correct_key),
        TAG_CORRECT_TERMS,
        cfg.correct_terms,
        next_row(),
    ));
    {
        let row_y = next_row();
        match &sidecar_line {
            Some((text, tag)) if *tag >= 0 => {
                content.addSubview(&action_button(mtm, &target, text, *tag, row_y));
            }
            Some((text, _)) => content.addSubview(&info_label(mtm, text, row_y)),
            None => content.addSubview(&info_label(mtm, "", row_y)),
        }
    }
    }

    if !MAS {
    {
        // SenseVoice+VAD 就绪状态，不绑在下拉框上：没有引擎要切。
        let y = next_row();
        let label = info_label(mtm, "", y);
        label.setFrame(rect(
            MARGIN + 18.0,
            y,
            SETTINGS_WIDTH - 2.0 * MARGIN - 18.0 - 110.0,
            ROW_H,
        ));
        let b = action_button(mtm, &target, "", TAG_SV_PAIR_DL, y);
        b.setFrame(rect(SETTINGS_WIDTH - MARGIN - 104.0, y, 104.0, ROW_H));
        content.addSubview(&label);
        content.addSubview(&b);
        SV_ROW.with(|r| *r.borrow_mut() = Some((label, b)));
        refresh_sv_row(lang);
    }
    }

    {
        // 语音识别和保留期并排：标题在上、下拉框在下，各占半行。
        // 以前标题用整行宽的 label、下拉框从 x=120 画起，英文会叠在一起。
        let y_cap = next_row();
        let y_ctl = next_row();
        let (x0, w0) = settings_column(0);
        let (x1, w1) = settings_column(1);
        if !MAS {
            content.addSubview(&column_caption(
                mtm,
                i18n::t(lang, Key::AsrEngineSection),
                x0,
                y_cap,
                w0,
            ));
        }
        content.addSubview(&column_caption(
            mtm,
            i18n::t(lang, Key::RetentionSection),
            if MAS { x0 } else { x1 },
            y_cap,
            if MAS { w0 } else { w1 },
        ));
        content.addSubview(&retention_popup(
            mtm,
            &target,
            lang,
            cfg.retention_days,
            if MAS { x0 } else { x1 },
            y_ctl,
            if MAS { w0 } else { w1 },
        ));
        if !MAS {
            let popup = asr_engine_popup(mtm, &target, x0, y_ctl, w0);
            content.addSubview(&popup);
            let mut rows = Vec::new();
            for (i, _m) in crate::qwen3::Qwen3Model::ALL.iter().enumerate() {
                let y = next_row();
                let label = info_label(mtm, "", y);
                label.setFrame(rect(MARGIN + 18.0, y, SETTINGS_WIDTH - 2.0 * MARGIN - 18.0 - 110.0, ROW_H));
                let b = action_button(mtm, &target, "", TAG_QWEN3_DL_BASE + i as isize, y);
                b.setFrame(rect(SETTINGS_WIDTH - MARGIN - 104.0, y, 104.0, ROW_H));
                content.addSubview(&label);
                content.addSubview(&b);
                rows.push((label, b));
            }
            QWEN3_ROWS.with(|r| *r.borrow_mut() = Some(Qwen3Rows { popup, rows }));
            refresh_qwen3_rows(lang);
        }
    }
    if !MAS {
    {
        // 播报声音（Agent24 简报/提醒的 TTS）：标题 + 下拉框一行，MeloTTS 安装状态一行。
        // 整行放，不挤进上面的两列——两列已经排满（语音识别 / 保留期）。
        let row_y = next_row();
        content.addSubview(&settings_caption(
            mtm,
            i18n::t(lang, Key::BriefingVoiceSection),
            row_y,
        ));
        let popup = briefing_tts_popup(mtm, &target, row_y);
        content.addSubview(&popup);
        let row_y = next_row();
        let label = info_label(mtm, "", row_y);
        label.setFrame(rect(
            MARGIN + 18.0,
            row_y,
            SETTINGS_WIDTH - 2.0 * MARGIN - 18.0 - 110.0,
            ROW_H,
        ));
        let b = action_button(mtm, &target, "", TAG_MELO_DL, row_y);
        b.setFrame(rect(SETTINGS_WIDTH - MARGIN - 104.0, row_y, 104.0, ROW_H));
        content.addSubview(&label);
        content.addSubview(&b);
        BRIEFING_ROW.with(|r| *r.borrow_mut() = Some((popup, label, b)));
        refresh_briefing_row(lang);
    }
    }
    if !MAS {
    {
        // Agent24 附着（T6.1.2）：状态 + 一个按钮（没配对 = 连接；配对了 = 断开）。
        let y = next_row();
        let label = info_label(mtm, "", y);
        label.setFrame(rect(MARGIN + 18.0, y, SETTINGS_WIDTH - 2.0 * MARGIN - 18.0 - 170.0, ROW_H));
        let b = action_button(mtm, &target, "", TAG_A24_PAIR, y);
        b.setFrame(rect(SETTINGS_WIDTH - MARGIN - 164.0, y, 164.0, ROW_H));
        content.addSubview(&label);
        content.addSubview(&b);
        A24_ROW.with(|r| *r.borrow_mut() = Some((label, b)));
        refresh_a24_row(lang);
    }
    }

    {
        let y = next_row();
        let (x0, w0) = settings_column(0);
        let (x1, w1) = settings_column(1);
        let left = action_button(
            mtm,
            &target,
            i18n::t(lang, Key::OpenTerms),
            TAG_OPEN_TERMS,
            y,
        );
        left.setFrame(rect(x0, y, w0, ROW_H));
        let right = action_button(
            mtm,
            &target,
            i18n::t(lang, Key::OpenCommands),
            TAG_OPEN_COMMANDS,
            y,
        );
        right.setFrame(rect(x1, y, w1, ROW_H));
        content.addSubview(&left);
        content.addSubview(&right);
    }
    {
        let y = next_row();
        let (x0, w0) = settings_column(0);
        let (x1, w1) = settings_column(1);
        let left = action_button(
            mtm,
            &target,
            i18n::t(lang, Key::OpenDataDir),
            TAG_OPEN_DATA,
            y,
        );
        left.setFrame(rect(x0, y, w0, ROW_H));
        let right = action_button(mtm, &target, i18n::t(lang, Key::ViewLog), TAG_OPEN_LOG, y);
        right.setFrame(rect(x1, y, w1, ROW_H));
        content.addSubview(&left);
        content.addSubview(&right);
    }

    window.setContentView(Some(&content));
}

/// 「语音识别」下拉框：SenseVoice / Qwen3 0.6B / Qwen3 1.7B。
/// 条目标题在 `refresh_qwen3_rows` 里刷（装没装好会变）。
fn asr_engine_popup(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    x: f64,
    y: f64,
    w: f64,
) -> Retained<NSPopUpButton> {
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        NSPopUpButton::alloc(mtm),
        rect(x, y, w, ROW_H),
        false,
    );
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    for i in 0..=crate::qwen3::Qwen3Model::ALL.len() {
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(""),
                None,
                &NSString::from_str(""),
            )
        };
        it.setTag(TAG_ASR_ENGINE_BASE + i as isize);
        menu.addItem(&it);
    }
    popup.setMenu(Some(&menu));
    unsafe {
        popup.setTarget(Some(AsRef::<AnyObject>::as_ref(target)));
        popup.setAction(Some(sel!(onPopup:)));
    }
    popup
}

/// 「播报声音」下拉框：MeloTTS 女声 / VoxCPM2。
/// 条目标题和选中项在 `refresh_briefing_row` 里刷（配置和下载状态会变）。
fn briefing_tts_popup(mtm: MainThreadMarker, target: &MenuTarget, y: f64) -> Retained<NSPopUpButton> {
    let popup = popup_on_row(mtm, y);
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    menu.addItem(&empty_menu_item(mtm, TAG_BRIEFING_TTS_BASE));
    menu.addItem(&empty_menu_item(mtm, TAG_BRIEFING_TTS_BASE + 1));
    popup.setMenu(Some(&menu));
    wire_popup(&popup, target);
    popup
}

/// 刷新设置窗口「播报声音」那一行：下拉框标题和选中项 + MeloTTS 安装状态 + 右边的按钮。
/// 窗口没打开时什么也不做。
fn refresh_briefing_row(lang: Lang) {
    BRIEFING_ROW.with(|r| {
        let r = r.borrow();
        let Some((popup, label, button)) = r.as_ref() else { return };
        let cfg = config::get();
        if let Some(menu) = popup.menu() {
            if let Some(it) = menu.itemAtIndex(0) {
                it.setTitle(&NSString::from_str(i18n::t(lang, Key::BriefingVoiceMelo)));
            }
            if let Some(it) = menu.itemAtIndex(1) {
                it.setTitle(&NSString::from_str(i18n::t(lang, Key::BriefingVoiceVoxCpm2)));
            }
        }
        popup.selectItemAtIndex(briefing_popup_index(cfg.briefing_tts_engine) as isize);
        let st = crate::melo::progress();
        label.setStringValue(&NSString::from_str(&i18n::briefing_melo_status(lang, st)));
        match i18n::briefing_melo_button(lang, st) {
            Some(t) => {
                button.setTitle(&NSString::from_str(t));
                button.setHidden(false);
                button.setEnabled(true);
            }
            None => button.setHidden(true),
        }
    });
}

/// 下拉框该选中哪一项：正在为某一档下载（用户选了它）时显示那一档，
/// 否则跟配置走。纯函数，测试钉住。
fn engine_popup_index(
    backend: crate::engine::AsrBackend,
    model: crate::qwen3::Qwen3Model,
    intent: Option<crate::qwen3::Qwen3Model>,
) -> usize {
    if let Some(m) = intent {
        return m.index() + 1;
    }
    match backend {
        crate::engine::AsrBackend::Builtin => 0,
        crate::engine::AsrBackend::SpeechSwift => model.index() + 1,
    }
}

/// 刷新设置窗口里 Qwen3 的控件。窗口没打开时什么也不做。
fn refresh_qwen3_rows(lang: Lang) {
    use crate::qwen3::{self, Qwen3Model};
    QWEN3_ROWS.with(|r| {
        let r = r.borrow();
        let Some(rows) = r.as_ref() else { return };
        let cfg = config::get();
        if let Some(menu) = rows.popup.menu() {
            if let Some(it) = menu.itemAtIndex(0) {
                it.setTitle(&NSString::from_str(i18n::t(lang, Key::AsrEngineSenseVoice)));
            }
            for (i, m) in Qwen3Model::ALL.iter().enumerate() {
                if let Some(it) = menu.itemAtIndex(i as isize + 1) {
                    let mb = m.total_bytes() / 1_000_000;
                    it.setTitle(&NSString::from_str(&i18n::qwen3_engine_option(lang, m.label(), mb, qwen3::is_ready(*m))));
                }
            }
        }
        // 意图只在「真的正在为它下载 / 校验」时才决定下拉框的选中项：下载失败或取消后，
        // 实际在用的仍是配置里那个引擎，下拉框停在没装好的那一档就是误导。
        let intent = QWEN3_INTENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|m| matches!(qwen3::state(*m), download::State::Downloading(_) | download::State::Verifying));
        rows.popup
            .selectItemAtIndex(engine_popup_index(cfg.asr_backend, cfg.qwen3_model, intent) as isize);
        for (m, (label, button)) in Qwen3Model::ALL.iter().zip(rows.rows.iter()) {
            let st = qwen3::state(*m);
            let mb = m.total_bytes() / 1_000_000;
            label.setStringValue(&NSString::from_str(&i18n::qwen3_status(
                lang,
                m.label(),
                mb,
                st,
                qwen3::progress_bytes(*m),
            )));
            match i18n::qwen3_button(lang, st) {
                Some(t) => {
                    button.setTitle(&NSString::from_str(t));
                    button.setHidden(false);
                    button.setEnabled(st != download::State::Verifying);
                }
                None => button.setHidden(true),
            }
        }
    });
}

/// 刷新设置窗口里的识别语言下拉框和泰语模型那一行。窗口没打开时什么也不做。
fn refresh_thai_settings(lang: Lang) {
    let state = download::state(&download::THAI);
    let wants_thai = *THAI_INTENT.lock().unwrap();
    let asr_lang = config::get().asr_lang;
    ASR_LANG_POPUP.with(|p| {
        let p = p.borrow();
        let Some(popup) = p.as_ref() else {
            return;
        };
        if let Some(menu) = popup.menu() {
            if let Some(it) = menu.itemAtIndex(0) {
                it.setTitle(&NSString::from_str(i18n::t(lang, Key::AsrLangAuto)));
            }
            if let Some(it) = menu.itemAtIndex(1) {
                it.setTitle(&NSString::from_str(&i18n::thai_option(lang, state)));
            }
        }
        let want = asr_lang_popup_index(asr_lang, state, wants_thai) as isize;
        if popup.indexOfSelectedItem() != want {
            popup.selectItemAtIndex(want);
        }
    });
    THAI_ROW.with(|r| {
        let r = r.borrow();
        let Some((label, button)) = r.as_ref() else {
            return;
        };
        label.setStringValue(&NSString::from_str(&i18n::thai_option(lang, state)));
        match thai_row_button(lang, state) {
            Some(t) => {
                button.setTitle(&NSString::from_str(t));
                button.setHidden(false);
                button.setEnabled(true);
            }
            None => button.setHidden(true),
        }
    });
}

/// 刷新设置窗口里 SenseVoice+VAD 那一行；文案复用 qwen3 的通用函数。
fn refresh_sv_row(lang: Lang) {
    SV_ROW.with(|r| {
        let r = r.borrow();
        let Some((label, button)) = r.as_ref() else {
            return;
        };
        let st = crate::builtin_download::state();
        label.setStringValue(&NSString::from_str(&i18n::qwen3_status(
            lang,
            "SenseVoice + VAD",
            256,
            st,
            crate::builtin_download::progress_bytes(),
        )));
        match i18n::qwen3_button(lang, st) {
            Some(t) => {
                button.setTitle(&NSString::from_str(t));
                button.setHidden(false);
                button.setEnabled(st != download::State::Verifying);
            }
            None => button.setHidden(true),
        }
    });
}

pub struct Tray {
    _item: Retained<NSStatusItem>,
    _timer: Retained<NSTimer>,
    _target: Retained<MenuTarget>,
}

/// 在主线程上装好菜单栏图标。必须在 `NSApplication::run()` 之前调用。
pub fn install(mtm: MainThreadMarker) -> Option<Tray> {
    let app = NSApplication::sharedApplication(mtm);
    // Accessory：只在菜单栏出现，不占 Dock、不抢焦点。
    // 不抢焦点这一点是自动上屏能工作的前提——前台窗口始终是用户的目标窗口。
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);

    if let Some(button) = item.button(mtm) {
        button.setTitle(&NSString::from_str(&title(config::get().ui_lang)));
    }

    let target = MenuTarget::new(mtm);
    CURRENT_TARGET.with(|t| *t.borrow_mut() = Some(target.clone()));
    let menu = NSMenu::init(NSMenu::alloc(mtm));
    menu.setAutoenablesItems(false);
    // 内容在 menuNeedsUpdate: 里填，这里只先建一次好让首次点击就有东西
    populate(&menu, mtm, &target);
    menu.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*target)));
    item.setMenu(Some(&menu));

    // 主线程定时器轮询状态。0.5s 足够让「录音中 Ns」看起来是活的，
    // 又不会因为频繁刷新而浪费。
    let item_for_timer = item.clone();
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(
            0.5,
            true,
            &block2::RcBlock::new(move |_t: core::ptr::NonNull<NSTimer>| {
                // 顺便在后台刷新一次边车健康状态。**不能在主线程探**
                // （见 populate 里的说明），所以丢给一个线程去做，
                // 主线程只读结果。用 CAS 保证同一时刻只有一个探测在飞。
                {
                    use std::sync::atomic::{AtomicBool, Ordering};
                    static PROBING: AtomicBool = AtomicBool::new(false);
                    if config::get().correct_terms
                        && PROBING
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                    {
                        std::thread::spawn(move || {
                            let cfg = config::get();
                            let url = cfg
                                .llm_url
                                .unwrap_or_else(|| crate::correct::DEFAULT_URL.to_string());
                            crate::sidecar::probe(&url);
                            PROBING.store(false, Ordering::SeqCst);
                        });
                    }
                }
                let mtm = MainThreadMarker::new_unchecked();
                // 设置窗口开着时刷新 Qwen3 的下载进度（关着就跳过，省事）
                let visible = SETTINGS_WINDOW.with(|w| w.borrow().as_ref().is_some_and(|w| w.isVisible()));
                if visible {
                    let lang = config::get().ui_lang;
                    // 界面语言变了就整页重画。不能在点击回调里做：那会拆掉
                    // 正在发 action 的下拉框。
                    let stale = SETTINGS_BUILT_LANG.with(|c| c.get() != Some(lang));
                    if stale {
                        SETTINGS_WINDOW.with(|slot| {
                            let slot = slot.borrow();
                            if let Some(window) = slot.as_ref() {
                                window.setTitle(&NSString::from_str(i18n::t(
                                    lang,
                                    Key::SettingsTitle,
                                )));
                                build_settings_content(mtm, window, &config::get(), lang);
                            }
                        });
                    } else {
                        refresh_qwen3_rows(lang);
                        refresh_a24_row(lang);
                        refresh_sv_row(lang);
                        refresh_thai_settings(lang);
                        refresh_briefing_row(lang);
                    }
                }
                if let Some(button) = item_for_timer.button(mtm) {
                    // 每次都重读语言，这样切换后标题最多 0.5s 就跟上
                    button.setTitle(&NSString::from_str(&title(config::get().ui_lang)));
                }
            }),
        )
    };

    Some(Tray {
        _item: item,
        _timer: timer,
        _target: target,
    })
}

/// 进入 AppKit 事件循环。不会返回。
pub fn run(mtm: MainThreadMarker) -> ! {
    let app = NSApplication::sharedApplication(mtm);
    app.run();
    unreachable!("NSApplication::run 不应返回")
}

/// 设置窗口的内容行数。必须和 `build_settings_content` 里 `next_row()` 的次数一致。
fn settings_row_count() -> usize {
    // 界面语言、识别语言、泰语状态
    // + 开机启动、录音提示音、录音上限、术语纠错
    // + 边车 + SenseVoice
    // + 语音识别/保留期的标题行和控件行
    // + 每个 Qwen3 一行 + 播报声音两行（下拉框 + 状态）+ Agent24
    // + 底部按钮两行
    if MAS {
        // 界面语言 + 提示音 + 录音上限 + 保留期两行 + 底部按钮两行
        return 1 + 1 + 1 + 2 + 2;
    }
    3 + 4 + 1 + 1 + 2 + crate::qwen3::Qwen3Model::ALL.len() + 2 + 1 + 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TalkMode;

    /// #164 评审 N7：口令确认开着时，整个待确认窗口都挂 🔐。
    #[test]
    fn vp_marker_covers_the_whole_pending_window_when_confirm_is_on() {
        assert!(vp_marker(true, false, false), "有意图就挂");
        assert!(vp_marker(false, true, true), "开关开 + 有待确认：挂");
        assert!(!vp_marker(false, true, false), "开关开但没待确认：不挂");
        assert!(!vp_marker(false, false, true), "开关关：待确认只是 ❓，不挂 🔐");
    }

    #[test]
    fn settings_columns_are_half_width_and_do_not_overlap() {
        let (x0, w0) = settings_column(0);
        let (x1, w1) = settings_column(1);
        assert!(x0 >= MARGIN);
        assert!(x0 + w0 <= x1, "左列画进了右列: {x0}+{w0} vs {x1}");
        assert!((w0 - w1).abs() < f64::EPSILON);
        let full = SETTINGS_WIDTH - 2.0 * MARGIN;
        assert!(w0 <= full * 0.5, "列宽应当不超过整行的一半");
        assert!(w0 > full * 0.45, "列宽应当接近整行的一半");
        assert!(x1 + w1 <= SETTINGS_WIDTH - MARGIN + 0.01);
    }

    /// 比 v0.28.1 多一行录音上限、两行播报声音。少算一行会把底部按钮裁出窗口。
    #[cfg(not(feature = "app-store"))]
    #[test]
    fn settings_window_counts_the_record_limit_row() {
        let v0281 = 3 + 3 + 1 + 1 + 2 + crate::qwen3::Qwen3Model::ALL.len() + 1 + 2;
        assert_eq!(settings_row_count(), v0281 + 1 + 2);
    }

    /// 「播报声音」下拉框的 tag ↔ 引擎反推：点哪一项就写哪个配置，
    /// 且 tag 不越界、不落进音色/设备/引擎区间。
    #[test]
    fn briefing_tts_tags_map_to_the_right_engine() {
        use config::BriefingEngine as B;
        assert_eq!(briefing_engine_for_tag(TAG_BRIEFING_TTS_BASE), Some(B::Melo));
        assert_eq!(briefing_engine_for_tag(TAG_BRIEFING_TTS_BASE + 1), Some(B::VoxCpm2));
        assert_eq!(briefing_engine_for_tag(TAG_BRIEFING_TTS_BASE + 2), None);
        assert_eq!(briefing_engine_for_tag(TAG_BRIEFING_TTS_BASE - 1), None);
        assert_eq!(briefing_popup_index(B::Melo), 0);
        assert_eq!(briefing_popup_index(B::VoxCpm2), 1);
        assert_eq!(voice_index_for_tag(TAG_BRIEFING_TTS_BASE), None);
        assert_eq!(voice_index_for_tag(TAG_BRIEFING_TTS_BASE + 1), None);
        assert_eq!(qwen3_model_for_tag(TAG_BRIEFING_TTS_BASE, TAG_QWEN3_DL_BASE), None);
        assert_eq!(qwen3_model_for_tag(TAG_BRIEFING_TTS_BASE, TAG_ASR_ENGINE_BASE + 1), None);
    }

    /// MeloTTS 状态行按钮的 tag 不能落进音色 / Qwen3 / 播报下拉框 / 设备任何一个区间。
    #[test]
    fn melo_dl_tag_stays_in_its_own_slot() {
        const {
            assert!(TAG_MELO_DL > TAG_THAI_RETRY);
            assert!(TAG_MELO_DL < TAG_RECORD_LIMIT_BASE);
            assert!(TAG_MELO_DL < TAG_DEVICE_BASE, "会被设备区吞掉");
        }
        assert_eq!(voice_index_for_tag(TAG_MELO_DL), None);
        assert_eq!(qwen3_model_for_tag(TAG_MELO_DL, TAG_QWEN3_DL_BASE), None);
        assert_eq!(qwen3_model_for_tag(TAG_MELO_DL, TAG_ASR_ENGINE_BASE + 1), None);
        assert_eq!(briefing_engine_for_tag(TAG_MELO_DL), None);
        assert!(!handle_briefing_tts(TAG_MELO_DL), "MeloTTS 按钮不是下拉框条目");
    }

    /// MAS 子集的设置窗口：界面语言 + 提示音 + 录音上限 + 保留期两行 + 底部两行。
    #[cfg(feature = "app-store")]
    #[test]
    fn mas_settings_window_row_count() {
        assert_eq!(settings_row_count(), 7);
    }

    #[test]
    fn record_limit_tags_stay_below_the_device_range() {
        assert_eq!(RECORD_LIMIT_KEYS.len(), crate::asr::RECORD_LIMIT_SECS.len());
        let end = TAG_RECORD_LIMIT_BASE + RECORD_LIMIT_KEYS.len() as isize;
        assert!(TAG_RECORD_LIMIT_BASE > TAG_THAI_RETRY);
        assert!(end <= TAG_DEVICE_BASE, "录音上限的 tag 会被设备区吞掉");
    }

    /// 10 分钟和 15 分钟都超过 255。停在 255 时菜单会冻在 4 分 15 秒。
    #[test]
    fn recording_clock_keeps_counting_past_four_minutes() {
        set_secs(900);
        assert_eq!(SECS.load(Ordering::Relaxed), 900);
        set_secs(0);
    }

    /// #97 评审：后台配对/撤销 panic 后，忙碌标志必须复位，否则按钮永久灰掉。
    #[test]
    fn busy_flag_resets_even_when_the_job_panics() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let h = spawn_busy(&FLAG, || panic!("模拟 pair() 在后台线程里 panic"))
            .expect("第一次应当抢到");
        assert!(h.join().is_err(), "job 确实 panic 了");
        assert!(!FLAG.load(Ordering::SeqCst), "panic 之后标志必须复位");
        // 复位之后还能再跑一次（按钮恢复可用）。
        let h = spawn_busy(&FLAG, || {}).expect("复位后应当能再抢到");
        h.join().unwrap();
        assert!(!FLAG.load(Ordering::SeqCst));
    }

    /// 正在跑的时候再点一次：不起第二个线程，标志保持 true 直到第一个结束。
    #[test]
    fn busy_flag_rejects_a_second_job_while_running() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let h = spawn_busy(&FLAG, move || {
            let _ = rx.recv();
        })
        .expect("第一次应当抢到");
        assert!(spawn_busy(&FLAG, || {}).is_none(), "在跑时不许再起一个");
        assert!(FLAG.load(Ordering::SeqCst));
        tx.send(()).unwrap();
        h.join().unwrap();
        assert!(!FLAG.load(Ordering::SeqCst));
    }

    /// **点哪一项就切到哪个模式**——这是这次菜单唯一不能靠人眼看出来的错法。
    #[test]
    fn update_marker_only_shows_when_a_newer_version_is_known() {
        assert_eq!(update_marker(true), "⬆");
        assert_eq!(update_marker(false), "");
    }

    #[cfg(not(feature = "app-store"))]
    #[test]
    fn update_menu_shows_install_only_with_a_release_and_disables_while_busy() {
        use crate::update::{Phase as P, Release, Snapshot};
        let rel = Release { version: "0.34.0".into(), asset: Err("x".into()) };
        let idle = Snapshot { phase: P::Idle, release: None };
        let e = update_menu_entries(Lang::Zh, &idle, true);
        assert_eq!(e.len(), 1, "没新版只有「检查更新」");
        assert_eq!(e[0].1, TAG_UPDATE_CHECK);
        let avail = Snapshot { phase: P::Available, release: Some(rel.clone()) };
        let e = update_menu_entries(Lang::Zh, &avail, true);
        assert_eq!(e.iter().map(|x| x.1).collect::<Vec<_>>(), vec![TAG_UPDATE_INSTALL, TAG_UPDATE_CHECK]);
        assert!(e[0].0.contains("v0.34.0"));
        let inst = Snapshot { phase: P::Installing, release: Some(rel) };
        let e = update_menu_entries(Lang::Zh, &inst, true);
        assert!(e.iter().all(|x| x.1 < 0), "安装中两项都不可点：{e:?}");
        let checking = Snapshot { phase: P::Checking, release: None };
        assert_eq!(update_menu_entries(Lang::En, &checking, true)[0].1, -1);
    }

    #[test]
    fn update_tags_do_not_collide_with_other_items() {
        for t in [TAG_UPDATE_CHECK, TAG_UPDATE_INSTALL] {
            assert!(t < TAG_TRIGGER_BASE);
            assert!(mode_for_tag(t).is_none() && translate_for_tag(t).is_none());
        }
        let fixed = [
            TAG_TOGGLE, TAG_AUTO_PASTE, TAG_OPEN_DATA, TAG_OPEN_LOG, TAG_QUIT, TAG_CORRECT_TERMS,
            TAG_OPEN_TERMS, TAG_START_SIDECAR, TAG_OPEN_COMMANDS, TAG_OPEN_SETTINGS, TAG_LAUNCH_AT_LOGIN,
            TAG_RECORD_CUE, TAG_QWEN3_RESIDENT, TAG_A24_PAIR, TAG_A24_UNPAIR, TAG_RESUME_STANDALONE,
        ];
        assert!(!fixed.contains(&TAG_UPDATE_CHECK) && !fixed.contains(&TAG_UPDATE_INSTALL));
    }

    #[test]
    fn mode_menu_tag_roundtrips_to_the_right_mode() {
        for mode in TalkMode::ALL.iter().copied() {
            let entries = mode_menu_entries(Lang::Zh, mode);
            let (_, tag, checked) = entries
                .iter()
                .find(|(_, _, checked)| *checked)
                .expect("当前模式必须被勾上");
            assert_eq!(
                mode_for_tag(*tag),
                Some(mode),
                "tag {tag} 反推出来的模式和勾选的那一项不一致（点它会切错）"
            );
        }
    }

    /// 两项都要在菜单里，而且**恰好一项被勾选**。
    /// 单开关式的「对话模式」勾选框会让人不知道自己现在在哪个模式里。
    #[test]
    fn mode_menu_lists_every_mode_and_checks_exactly_one() {
        for lang in Lang::ALL.iter().copied() {
            let entries = mode_menu_entries(lang, TalkMode::Conversation);
            assert_eq!(entries.len(), TalkMode::ALL.len());
            assert_eq!(entries.iter().filter(|(_, _, c)| *c).count(), 1);
            for (title, _, _) in &entries {
                assert!(!title.trim().is_empty(), "空标题的菜单项等于没有这一项");
            }
        }
    }

    /// 三种语言的文案不能撞车：撞了就等于没有区分。
    #[test]
    fn translate_menu_tags_map_to_the_right_value_and_one_is_checked() {
        use config::InputTranslate as T;
        for current in T::ALL {
            let entries = translate_menu_entries(Lang::En, *current);
            assert_eq!(entries.len(), 4);
            assert_eq!(entries.iter().filter(|e| e.2).count(), 1, "恰好一项勾选");
            for (i, (title, tag, checked)) in entries.iter().enumerate() {
                assert_eq!(translate_for_tag(*tag), Some(T::ALL[i]), "{title}：tag 解回的值必须是自己");
                assert_eq!(*checked, T::ALL[i] == *current);
            }
        }
        // 固定对应：原文 / 英 / 中 / 泰
        let e = translate_menu_entries(Lang::Zh, T::Th);
        assert_eq!(translate_for_tag(e[0].1), Some(T::Off));
        assert_eq!(translate_for_tag(e[1].1), Some(T::En));
        assert_eq!(translate_for_tag(e[2].1), Some(T::Zh));
        assert_eq!(translate_for_tag(e[3].1), Some(T::Th));
        assert!(e[3].2);
    }

    #[test]
    fn translate_tags_do_not_collide_with_other_menus() {
        for tag in [TAG_TRANSLATE_BASE - 1, TAG_TRANSLATE_BASE + 4, TAG_TRANSLATE_BASE + 49] {
            assert_eq!(translate_for_tag(tag), None, "{tag}");
        }
        for t in 0..4 {
            let tag = TAG_TRANSLATE_BASE + t;
            assert_eq!(mode_for_tag(tag), None, "翻译 tag {tag} 不能被模式菜单认走");
            assert!(tag.checked_sub(TAG_STYLE_BASE).map_or(true, |i| i < 0), "{tag} 不能落进语系段");
        }
        assert_eq!(translate_for_tag(TAG_MODE_BASE), None);
        assert_eq!(translate_for_tag(TAG_STYLE_BASE), None);
    }

    #[test]
    fn rate_tags_decode_and_stay_out_of_tone_and_style() {
        assert_eq!(rate_for_tag(TAG_RATE_BASE + 1), Some(1.0));
        assert_eq!(rate_for_tag(TAG_RATE_BASE + RATE_OPTIONS.len() as isize), None);
        assert_eq!(rate_for_tag(TAG_TONE_BASE), None);
        for i in 0..RATE_OPTIONS.len() as isize {
            let tag = TAG_RATE_BASE + i;
            assert!(crate::talk::TONE_OPTIONS.get((tag - TAG_TONE_BASE) as usize).is_none());
            assert!(crate::talk::STYLE_OPTIONS.get((tag - TAG_STYLE_BASE) as usize).is_none());
            assert!(voice_index_for_tag(tag).is_none());
            let r = RATE_OPTIONS[i as usize];
            assert_eq!(config::clamp_tts_rate(r), r, "菜单里的语速必须在可用区间内");
        }
    }

    #[test]
    fn translate_marker_only_shows_when_it_will_actually_translate() {
        use config::{InputTranslate as T, TalkMode as M};
        assert_eq!(translate_marker(M::InputMethod, T::Off), "", "默认不多背字符");
        assert_eq!(translate_marker(M::InputMethod, T::En), "→EN");
        assert_eq!(translate_marker(M::InputMethod, T::Zh), "→ZH");
        assert_eq!(translate_marker(M::InputMethod, T::Th), "→TH");
        for t in T::ALL {
            assert_eq!(translate_marker(M::Conversation, *t), "", "对话模式不翻译、不显示");
        }
    }

    #[test]
    fn translate_titles_exist_in_all_languages() {
        for lang in Lang::ALL {
            let titles: Vec<String> =
                translate_menu_entries(lang, config::InputTranslate::Off).into_iter().map(|e| e.0).collect();
            let mut uniq = titles.clone();
            uniq.sort();
            uniq.dedup();
            assert_eq!(uniq.len(), 4, "{lang:?} 四项标题必须互不相同：{titles:?}");
        }
    }

    #[test]
    fn mode_titles_differ_per_language_and_per_mode() {
        for lang in Lang::ALL.iter().copied() {
            let entries = mode_menu_entries(lang, TalkMode::InputMethod);
            assert_ne!(entries[0].0, entries[1].0, "{lang:?} 下两个模式标题相同");
        }
    }

    /// 模式小标记：**只在对话模式加**，而且不能把「正在录音」那个更急的指示挤掉。
    #[test]
    fn mode_marker_is_appended_only_in_conversation() {
        let marker = |mode: config::TalkMode, base: &str| match mode {
            config::TalkMode::Conversation => format!("{base}💬"),
            config::TalkMode::InputMethod => base.to_string(),
        };
        use config::TalkMode::{Conversation, InputMethod};
        assert_eq!(marker(InputMethod, "🎙"), "🎙", "默认模式不该多背一个字符");
        assert_eq!(marker(Conversation, "🎙"), "🎙💬");
        // 录音中：计时在前、标记在后，计时不被挤掉
        assert_eq!(marker(Conversation, "● 7s"), "● 7s💬");
        assert!(marker(Conversation, "● 7s").starts_with("● 7s"));
    }

    /// tag ↔ 模型的反推：点哪一档就下 / 切哪一档，两段 tag 都不越界。
    #[test]
    fn qwen3_tags_map_to_the_right_model() {
        use crate::qwen3::Qwen3Model;
        for (i, m) in Qwen3Model::ALL.iter().enumerate() {
            assert_eq!(qwen3_model_for_tag(TAG_ASR_ENGINE_BASE + 1 + i as isize, TAG_ASR_ENGINE_BASE + 1), Some(*m));
            assert_eq!(qwen3_model_for_tag(TAG_QWEN3_DL_BASE + i as isize, TAG_QWEN3_DL_BASE), Some(*m));
        }
        assert_eq!(qwen3_model_for_tag(TAG_ASR_ENGINE_BASE, TAG_ASR_ENGINE_BASE + 1), None, "SenseVoice 那项不是 Qwen3");
        assert_eq!(qwen3_model_for_tag(TAG_QWEN3_DL_BASE + 2, TAG_QWEN3_DL_BASE), None);
        // 都要落在设备区（1000+）之前，否则会被 `t >= TAG_DEVICE_BASE` 吞掉
        assert!(TAG_QWEN3_DL_BASE + (Qwen3Model::ALL.len() as isize) < TAG_DEVICE_BASE);
    }

    /// 音色区间有上界：900/950/1000 不能被当成第 100/150/200 条音色。
    #[test]
    fn voice_tags_do_not_swallow_other_ranges() {
        assert_eq!(voice_index_for_tag(TAG_VOICE_BASE), Some(0));
        assert_eq!(voice_index_for_tag(TAG_ASR_ENGINE_BASE - 1), Some(VOICE_TAG_SPAN - 1));
        assert_eq!(voice_index_for_tag(TAG_ASR_ENGINE_BASE), None);
        assert_eq!(voice_index_for_tag(TAG_QWEN3_DL_BASE), None);
        assert_eq!(voice_index_for_tag(TAG_DEVICE_BASE), None);
        assert_eq!(voice_index_for_tag(TAG_TONE_BASE), None);
    }

    /// PR #106 评审非阻塞①：恢复窗口期内用户重选了同一个模型，不该被当成
    /// 「用户选了别的」。
    #[test]
    fn should_switch_back_honors_either_recovering_or_user_intent() {
        use crate::qwen3::Qwen3Model::{Large, Small};
        assert!(should_switch_back(Some(Small), None, Small), "恢复标记对得上");
        assert!(should_switch_back(None, Some(Small), Small), "恢复窗口期内用户重选了同一个模型");
        assert!(!should_switch_back(None, None, Small), "两个都没对上：用户选了别的，或者 flag 被清掉了");
        assert!(!should_switch_back(Some(Large), Some(Large), Small), "两条线索都指向别的模型");
        assert!(should_switch_back(Some(Small), Some(Large), Small), "只要有一条对上就该换");
    }

    /// PR #106 评审第 3 轮阻塞项：恢复窗口期用户选了 SenseVoice（或别的模型）之后，
    /// 磁盘上的恢复标记必须跟内存 flag 一起清，否则未来某次重新出现 gap 时会把
    /// 用户早就放弃的模型又恢复回来。
    ///
    /// 场景：恢复中（标记写着 `Small`）→ 用户选了 SenseVoice（`abandon_qwen3_recovery`）
    /// → 标记被清 → 再模拟一次 gap 启动（`recovery_decision`，配置这时已经是
    /// `builtin`）→ 不发起恢复；就算假设性地跑到 `should_switch_back`，两条线索
    /// 也都是 `None`，不会切回。
    ///
    /// ⚠️ **`#[ignore]`**：`qwen3::root()` 依赖 `download::DATA_ROOT`，是一个
    /// 进程级 `OnceLock`，默认 `cargo test` 里没人设过它（唯一会设的那条测试
    /// ——`asr.rs::prompt_actually_changes_real_whisper_output`——同样是
    /// `#[ignore]`）。单独跑：`cargo test -- --ignored
    /// abandoning_recovery_clears_the_marker_so_a_future_gap_does_not_restart_it`。
    #[test]
    #[ignore]
    fn abandoning_recovery_clears_the_marker_so_a_future_gap_does_not_restart_it() {
        use crate::qwen3::{self, Qwen3Model::Small};
        let data_root = crate::testutil::tmpdir("agentear-abandon-recovery");
        // `write_marker` 不会自己建父目录——真实运行时这个目录在 qwen3
        // 运行时/模型装好的过程里早就建过了，这里手工补上。
        std::fs::create_dir_all(data_root.join("models").join("qwen3")).unwrap();
        crate::download::set_data_root(data_root);

        // 恢复中：main.rs 的 Download 分支会先写标记。
        qwen3::write_recovering_marker(Small).expect("写标记失败");
        assert_eq!(qwen3::read_recovering_marker(), Some(Small), "前置条件：标记真的写进去了");
        *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Small);

        // 用户在这个窗口期选了 SenseVoice。
        abandon_qwen3_recovery();

        assert_eq!(qwen3::read_recovering_marker(), None, "磁盘标记必须被清掉");
        assert_eq!(
            *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()),
            None,
            "内存 flag 也要清"
        );

        // 再模拟一次 gap 启动：配置这时已经是 builtin（用户刚选的），标记也没了。
        let action = qwen3::recovery_decision(
            /* gap */ true,
            qwen3::read_recovering_marker().is_some(),
            /* configured_backend_is_speech_swift */ false,
            /* is_daemon */ true,
            /* model_ready */ false,
        );
        assert_eq!(action, qwen3::RecoveryAction::None, "不该重新发起对用户已放弃模型的恢复");

        // 就算假设性地跑到完成回调，两条线索也都对不上，不会切回去。
        assert!(!should_switch_back(
            *QWEN3_RECOVERING.lock().unwrap_or_else(|e| e.into_inner()),
            *QWEN3_INTENT.lock().unwrap_or_else(|e| e.into_inner()),
            Small
        ));
    }

    /// 新安装：界面英语、识别自动。点了泰语之后，模型还没就绪也要停在泰语那一项上。
    #[test]
    fn settings_start_in_english_and_keep_thai_selected_while_the_model_downloads() {
        use download::Fail;
        use download::State::{Absent, Downloading, Failed, Ready, Verifying};
        assert_eq!(Lang::default(), Lang::En, "新安装的界面语言是英语");
        assert_eq!(AsrLang::default(), AsrLang::Auto);
        assert!(!ui_choice_also_selects_thai(Lang::En));
        assert!(!ui_choice_also_selects_thai(Lang::Zh));
        assert!(
            ui_choice_also_selects_thai(Lang::Th),
            "点「ไทย」要连带去要泰语识别"
        );
        assert_eq!(asr_lang_popup_index(AsrLang::Auto, Absent, false), 0);
        assert_eq!(
            asr_lang_popup_index(AsrLang::Auto, Absent, true),
            1,
            "刚选泰语、进度还没报上来"
        );
        assert_eq!(asr_lang_popup_index(AsrLang::Auto, Downloading(7), true), 1);
        assert_eq!(asr_lang_popup_index(AsrLang::Auto, Verifying, true), 1);
        assert_eq!(
            asr_lang_popup_index(AsrLang::Auto, Failed(Fail::Network), true),
            1
        );
        assert_eq!(asr_lang_popup_index(AsrLang::Thai, Ready, false), 1);
        assert_eq!(asr_lang_popup_index(AsrLang::Thai, Ready, true), 1);
        assert_eq!(
            asr_lang_popup_index(AsrLang::Auto, Downloading(7), false),
            0,
            "改回自动后不再停在泰语"
        );
        assert_eq!(
            asr_lang_popup_index(AsrLang::Thai, Absent, false),
            0,
            "配置写着泰语但模型不在，不假装已选中"
        );
        assert!(TAG_THAI_RETRY < TAG_DEVICE_BASE, "重试按钮不能落进设备区");
        assert_eq!(voice_index_for_tag(TAG_THAI_RETRY), None);
        assert_eq!(thai_row_button(Lang::En, Absent), Some("Download"));
        assert_eq!(
            thai_row_button(Lang::En, Failed(Fail::Network)),
            Some("Retry")
        );
        assert_eq!(
            thai_row_button(Lang::En, Failed(Fail::Cancelled)),
            Some("Resume")
        );
        assert_eq!(
            thai_row_button(Lang::En, Downloading(1)),
            None,
            "没有取消入口，不能显示假的 Cancel"
        );
        assert_eq!(thai_row_button(Lang::En, Verifying), None);
        assert_eq!(thai_row_button(Lang::En, Ready), None);
    }

    #[test]
    fn engine_popup_follows_intent_then_config() {
        use crate::engine::AsrBackend::{Builtin, SpeechSwift};
        use crate::qwen3::Qwen3Model::{Large, Small};
        assert_eq!(engine_popup_index(Builtin, Small, None), 0);
        assert_eq!(engine_popup_index(SpeechSwift, Small, None), 1);
        assert_eq!(engine_popup_index(SpeechSwift, Large, None), 2);
        assert_eq!(engine_popup_index(Builtin, Small, Some(Large)), 2, "正在为 1.7B 下载时显示 1.7B");
    }

    /// 不属于模式区的 tag 一律返回 None——否则别的菜单项会被误当成模式切换。
    #[test]
    fn unrelated_tags_are_not_modes() {
        for tag in [TAG_TOGGLE, TAG_QUIT, TAG_MODE_BASE - 1, TAG_MODE_BASE + 99] {
            assert_eq!(mode_for_tag(tag), None, "tag {tag} 不该被当成模式");
        }
    }
}
