//! 界面语言。**存的是菜单上显示什么字。**
//!
//! 和「识别语言」分开存：界面可以是英文、识别走泰语，反过来也行。
//! 有一个产品例外（`tray` 里界面语言切到泰语时）：泰语同事在英语界面里
//! 点「ไทย」就该开始下泰语模型，不必先分清「界面」和「识别」这两个词。
//! 从泰语界面改回英文或中文**不会**把识别语言改回去。
//!
//! ## 为什么 `t()` 要显式传 `lang`，而不是读一个全局「当前语言」
//!
//! 全局单例在这里没有必要，还会引出线程安全问题：录音状态在工作线程里变，
//! 菜单和标题在主线程里画。而**只有主线程需要翻译**——工作线程只更新原子
//! 状态位，从不碰文案。显式传参把这件事写进了类型里，零隐式状态。
//!
//! ## 漏翻译为什么是编译错误
//!
//! `t()` 对 `Key` 做穷尽匹配且**不写 `_` 通配分支**，每个分支又必须给
//! `pick()` 三个语言的字符串。所以加一个 `Key` 而不给全三种语言，
//! 编译不过。
//!
//! 编译器管得了「有没有」，管不了「对不对」——泰文栏里误粘英文、占位符
//! 对不上、菜单被撑太宽，这些只能靠 `tests` 里的快照和人工过一遍。
//! **泰文文案尚未经母语者校对**，见 `docs/plan-i18n-thai.md` §6。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    /// 默认。AgentEar 面向的不只是中文用户，英文是最安全的起点。
    #[default]
    En,
    Zh,
    Th,
}

impl Lang {
    /// 语言自己的名字，**永远用该语言书写**——菜单里列出选项时，
    /// 「中文」不应该在英文界面下显示成 "Chinese"，否则找不着。
    pub fn endonym(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Zh => "中文",
            Lang::Th => "ไทย",
        }
    }

    pub const ALL: [Lang; 3] = [Lang::En, Lang::Zh, Lang::Th];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    StartRecording,
    Transcribing,
    /// 菜单栏标题里的「转写中」。**要比菜单里那条短**——菜单栏寸土寸金。
    TitleTranscribing,
    /// 模式这一节：输入法 / 对话。**放在最上面**——它决定按一下键会发生什么，
    /// 是这份菜单里唯一会改变「主行为」的开关。
    ModeSection,
    /// 输入法输出（翻译输入）子菜单标题与四个选项。只在输入法模式下生效。
    TranslateSection,
    TranslateOff,
    TranslateEn,
    TranslateZh,
    TranslateTh,
    /// 说话这一栏（语系/语气/音色）的父项。三项只在对话模式有意义，
    /// 但**不做条件隐藏**——菜单里少一项比多一项更容易让人以为功能没了。
    SpeechSection,
    StyleSection,
    /// 说话 → 方言（与「语言」分开的另一栏）。
    DialectSection,
    ToneSection,
    VoiceSection,
    /// 音色那一栏标题里显示「默认」用。
    VoiceDefault,
    /// 音色库为空时的占位项。
    VoiceNone,
    ModeInputMethod,
    ModeConversation,
    /// 短名，给菜单标题用（`模式：输入法` 这种）。**不要拿长文案当标题**——
    /// 长到折行的标题在菜单栏里看不全。
    ModeInputShort,
    ModeConversationShort,
    TriggerSection,
    TriggerRightCommand,
    TriggerRightCommandNoPerm,
    TriggerCtrlShiftR,
    InputDeviceSection,
    AutoPaste,
    RetentionSection,
    Retention7,
    Retention30,
    Retention90,
    RetentionNever,
    LanguageSection,
    /// 识别语言这一节。**和 `LanguageSection`（界面语言）是两回事**，
    /// 菜单里挨着放，文案必须让人一眼分清哪个管显示、哪个管识别。
    AsrLangSection,
    AsrLangAuto,
    /// 术语纠错开关。文案要说清**代价**——它让上屏从 0.3 秒变成 1–3 秒。
    CorrectTerms,
    CorrectTermsOffline,
    /// 打开术语表文件供用户编辑。
    OpenTerms,
    /// 打开语音指令表（`commands.json`）供用户编辑。
    OpenCommands,
    /// 边车状态：可用 / 未启动 / 端口被别的程序占了。
    SidecarUp,
    SidecarDown,
    SidecarWrongService,
    OpenDataDir,
    ViewLog,
    Quit,
    /// 菜单栏里的「设置…」入口，点了弹出原生设置窗口。
    OpenSettings,
    /// 设置窗口的标题栏文字。
    SettingsTitle,
    /// 开机自动启动开关（写 LaunchAgent）。
    LaunchAtLogin,
    /// 录音开始/结束提示音开关（`cue.rs`）。
    RecordCue,
    /// 设置窗口：单次录音最长多久。标题里写明默认是 5 分钟。
    RecordLimitSection,
    /// 5 分钟，默认档。选项文字里也要写「默认」。
    RecordLimit5,
    /// 10 分钟。
    RecordLimit10,
    /// 15 分钟。设置里最长的一档。
    RecordLimit15,
    /// 设置窗口「语音识别」那一行的标签（SenseVoice / Qwen3-ASR 二选一）。
    AsrEngineSection,
    /// 「语音识别」下拉框里随包的那一项。
    AsrEngineSenseVoice,
    /// 菜单栏：Qwen3-ASR 常驻开关。**标题里写明代价**（快多少、占多少内存），
    /// 用户在点之前就该知道拿什么换什么。
    Qwen3Resident,
    /// 设置窗口：与 Agent24 配对（代跑 `agent24 os attach add`，A3 §3.6）。
    Agent24Connect,
    /// 设置窗口：撤销与 Agent24 的配对。
    Agent24Disconnect,
    /// 菜单栏：与 Agent24 断开且停听时，手动回到独立模式（B5）。
    ResumeStandalone,
    /// 「声纹口令」子菜单标题（不带状态后缀；状态后缀走 `vp_section_title`）。
    VpSection,
    /// 子菜单「录入声纹」。
    VpEnroll,
    /// 模型下载中，录入项不可点时的标题。
    VpModelDownloading,
    /// 子菜单「验证一次」。
    VpVerifyOnce,
    /// 验证一次但还没录入声纹时的置灰标题。
    VpVerifyNeedsProfile,
    /// 验证一次但还没设规则时的置灰标题。
    VpVerifyNeedsRule,
    /// 子菜单「设置口令规则…」。
    VpSetRule,
    /// 勾选项「向外动作用口令确认」（`voiceprint_confirm`）。
    VpConfirmToggle,
    /// 子菜单「删除声纹」。
    VpDelete,
    /// 设置窗口「播报声音」那一行的标签（Agent24 发来的每日简报/提醒用哪个 TTS）。
    BriefingVoiceSection,
    /// 「播报声音」下拉框：MeloTTS 女声（默认，轻量，约 200 MB 按需下载）。
    BriefingVoiceMelo,
    /// 「播报声音」下拉框：VoxCPM2（即现有对话 TTS，音色更好、可选方言）。
    BriefingVoiceVoxCpm2,
    /// 说话 → 语速（`tts_rate`，afplay -r）。
    RateSection,
    /// 说话 → 语气：当前选了方言时附在标题后（方言档边车不拼语气）。
    ToneIgnoredByDialect,
    /// 说话菜单顶部的提示行：播报引擎是 MeloTTS 时哪些项不生效。
    MeloSpeechNote,
    /// 说话 → 方言下面的提示行：选了中文方言 / 台湾腔时，正文改写靠理解层模型。
    DialectNeedsOrnith,
}

/// 设置窗口里 Agent24 连接状态那一行（T6.1.2）。每个状态都要说清**下一步该做什么**。
pub fn agent24_status(lang: Lang, st: &crate::a3::LinkStatus) -> &'static str {
    use crate::a3::{LinkStatus as L, StopReason as R};
    match st {
        L::Unpaired => pick(lang, "Agent24: not paired", "Agent24：未配对", "Agent24: ยังไม่จับคู่"),
        L::Connecting => pick(lang, "Agent24: connecting…", "Agent24：连接中……", "Agent24: กำลังเชื่อมต่อ…"),
        L::Connected => pick(lang, "Agent24: connected (ears & mouth)", "Agent24：已连接（作为耳朵和嘴巴）", "Agent24: เชื่อมต่อแล้ว"),
        L::DisconnectedStandalone => pick(
            lang,
            "Agent24: offline — running standalone, will reconnect",
            "Agent24：未连上——独立模式运行中，会自动重连",
            "Agent24: ออฟไลน์ — ใช้งานเดี่ยว จะเชื่อมต่อใหม่",
        ),
        L::DisconnectedStopped => pick(
            lang,
            "Agent24: disconnected — not listening (resume standalone from the menu)",
            "Agent24：已断开——停听中（可在菜单里恢复独立模式）",
            "Agent24: ขาดการเชื่อมต่อ — หยุดฟัง",
        ),
        L::NeedsAction(R::Repair) => pick(lang, "Agent24: pairing invalid — connect again", "Agent24：配对失效——请重新连接", "Agent24: การจับคู่ใช้ไม่ได้ — เชื่อมต่อใหม่"),
        L::NeedsAction(R::Upgrade) => pick(lang, "Agent24: version mismatch — upgrade AgentEar or Agent24", "Agent24：版本不兼容——请升级 AgentEar 或 Agent24", "Agent24: เวอร์ชันไม่ตรงกัน — กรุณาอัปเกรด"),
        L::NeedsAction(R::Disabled) => pick(lang, "Agent24: disabled in Agent24 — re-enable it there, then connect", "Agent24：已在 Agent24 里停用——那边重新启用后再连接", "Agent24: ถูกปิดใน Agent24"),
        L::NeedsAction(R::ConfirmOnHost) => pick(lang, "Agent24: permission change needs confirming in Agent24", "Agent24：权限变更需要在 Agent24 那边确认", "Agent24: ต้องยืนยันการเปลี่ยนสิทธิ์ใน Agent24"),
        L::NeedsAction(R::Protocol) => pick(lang, "Agent24: protocol error — see the log", "Agent24：协议错误——请看日志", "Agent24: ข้อผิดพลาดโปรโตคอล — ดูบันทึก"),
    }
}

/// 三种语言的文案。参数顺序固定 `(en, zh, th)`。
fn pick(lang: Lang, en: &'static str, zh: &'static str, th: &'static str) -> &'static str {
    match lang {
        Lang::En => en,
        Lang::Zh => zh,
        Lang::Th => th,
    }
}

pub fn t(lang: Lang, key: Key) -> &'static str {
    use Key as K;
    match key {
        K::StartRecording => pick(lang, "● Start Recording", "● 开始录音", "● เริ่มบันทึกเสียง"),
        K::Transcribing => pick(lang, "◌ Transcribing…", "◌ 转写中……", "◌ กำลังถอดความ…"),
        K::TitleTranscribing => pick(lang, "◌ ASR", "◌ 转写中", "◌ ถอดความ"),
        K::ModeSection => pick(lang, "Mode", "模式", "โหมด"),
        K::TranslateSection => pick(lang, "Input output", "输入法输出", "ผลลัพธ์การพิมพ์"),
        K::TranslateOff => pick(lang, "Original", "原文", "ต้นฉบับ"),
        K::TranslateEn => pick(lang, "→ English", "→ 英文", "→ อังกฤษ"),
        K::TranslateZh => pick(lang, "→ Chinese", "→ 中文", "→ จีน"),
        K::TranslateTh => pick(lang, "→ Thai", "→ 泰语", "→ ไทย"),
        K::SpeechSection => pick(lang, "Voice Output", "说话", "เสียงพูด"),
        K::StyleSection => pick(lang, "Language", "语言", "ภาษา"),
        K::DialectSection => pick(lang, "Dialect / Accent", "方言 / 口音", "สำเนียง"),
        K::ToneSection => pick(lang, "Tone", "语气", "โทนเสียง"),
        K::VoiceSection => pick(lang, "Voice", "音色", "เสียง"),
        K::VoiceDefault => pick(lang, "default", "默认", "ค่าเริ่มต้น"),
        K::VoiceNone => pick(lang, "(no voices found)", "（音色库里没有音色）", "（ไม่พบเสียง）"),
        K::ModeInputShort => pick(lang, "Input", "输入法", "พิมพ์"),
        K::ModeConversationShort => pick(lang, "Talk", "对话", "สนทนา"),
        // 文案要说清**按一下键会发生什么**，而不是丢两个抽象名词给用户。
        K::ModeInputMethod => pick(
            lang,
            "Type & paste (no voice)",
            "输入法模式（只上屏，不出声）",
            "โหมดพิมพ์ (ไม่พูด)",
        ),
        K::ModeConversation => pick(
            lang,
            "Conversation (answers out loud)",
            "对话模式（说一句答一句）",
            "โหมดสนทนา (ตอบด้วยเสียง)",
        ),
        K::TriggerSection => pick(lang, "Trigger Key", "触发键", "ปุ่มลัด"),
        // 手势写进文案：菜单里唯一能告诉用户「双击 = 对话模式」的地方就是这里，
        // 否则他只能猜（jason 2026-09-14 就是找不到入口才提的这条）。
        K::TriggerRightCommand => pick(
            lang,
            "Right Command: tap = typing, double-tap = talk",
            "右 Command：单击 = 输入法，双击 = 对话",
            "Command ขวา: แตะ = พิมพ์, แตะสองครั้ง = สนทนา",
        ),
        K::TriggerRightCommandNoPerm => pick(
            lang,
            "Tap Right Command (needs Accessibility)",
            "轻点右 Command（需辅助功能权限）",
            "แตะปุ่ม Command ขวา (ต้องการสิทธิ์ Accessibility)",
        ),
        // 键名不翻译：它是键盘上印的字，翻了反而找不到
        K::TriggerCtrlShiftR => pick(lang, "Ctrl+Shift+R", "Ctrl+Shift+R", "Ctrl+Shift+R"),
        K::InputDeviceSection => pick(lang, "Input Device", "输入设备", "อุปกรณ์รับเสียง"),
        K::AutoPaste => pick(
            lang,
            "Auto-paste at cursor",
            "自动上屏（粘到光标处）",
            "วางอัตโนมัติที่เคอร์เซอร์",
        ),
        K::RetentionSection => pick(lang, "Keep Raw Audio", "原始音频保留", "เก็บเสียงต้นฉบับ"),
        K::Retention7 => pick(lang, "7 days", "7 天", "7 วัน"),
        K::Retention30 => pick(lang, "30 days", "30 天", "30 วัน"),
        K::Retention90 => pick(lang, "90 days", "90 天", "90 วัน"),
        K::RetentionNever => pick(lang, "Never delete", "永不清理", "ไม่ลบ"),
        K::LanguageSection => pick(lang, "Interface Language", "界面语言", "ภาษาของเมนู"),
        K::AsrLangSection => pick(
            lang,
            "Recognition Language",
            "识别语言",
            "ภาษาที่ใช้ถอดความ",
        ),
        // 把支持的语种列出来，而不是只写「自动」——用户得知道自动都包括谁，
        // 否则「为什么我说泰语它转不出来」这个问题永远要问一遍。
        K::AsrLangAuto => pick(
            lang,
            "Auto (ZH / EN / JA / KO / Cantonese)",
            "自动（中 / 英 / 日 / 韩 / 粤）",
            "อัตโนมัติ (จีน / อังกฤษ / ญี่ปุ่น / เกาหลี / กวางตุ้ง)",
        ),
        // 括号里那句是重点：用户得知道开了它要多等几秒，
        // 否则会以为程序卡了。
        // 不写死秒数：实测短句 1–3 秒，但两分半的录音要 10 秒
        // （耗时随字数走，见 benchmarks-m2.md §8.2）。写「1–3 秒」
        // 会让长录音的用户以为程序卡了。
        K::CorrectTerms => pick(
            lang,
            "Fix technical terms (slower)",
            "技术术语纠错（会变慢）",
            "แก้คำศัพท์เทคนิค (ช้าลง)",
        ),
        K::CorrectTermsOffline => pick(
            lang,
            "Fix technical terms (service not running)",
            "技术术语纠错（服务未启动）",
            "แก้คำศัพท์เทคนิค (บริการยังไม่ทำงาน)",
        ),
        // 文案要说清**改完什么时候生效**：不说的话用户改完会以为要重启。
        K::OpenCommands => pick(
            lang,
            "Open Voice Commands",
            "打开语音指令表",
            "เปิดตารางคำสั่งเสียง",
        ),
        K::OpenTerms => pick(
            lang,
            "Edit Term List (applies next recording)",
            "编辑术语表（下次录音生效）",
            "แก้ไขรายการคำศัพท์ (มีผลครั้งถัดไป)",
        ),
        // 状态行是**给"勾了却没效果"这个困惑准备的**：
        // 纠错开着而边车没起时，用户看到的只是"没反应"，
        // 不给状态他无从知道问题在哪。
        K::SidecarUp => pick(lang, "  ↳ engine: running", "  ↳ 引擎：运行中", "  ↳ เอนจิน: ทำงานอยู่"),
        K::SidecarDown => pick(
            lang,
            "  ↳ engine: not running (click to start)",
            "  ↳ 引擎：未启动（点击拉起）",
            "  ↳ เอนจิน: ยังไม่ทำงาน (แตะเพื่อเริ่ม)",
        ),
        // 这一档要单列：端口被占和"没起来"的处置完全不同——
        // 前者再拉起也没用，得先腾出端口或改配置里的地址。
        K::SidecarWrongService => pick(
            lang,
            "  ↳ engine: port taken by another app",
            "  ↳ 引擎：端口被别的程序占了",
            "  ↳ เอนจิน: พอร์ตถูกโปรแกรมอื่นใช้",
        ),
        K::OpenDataDir => pick(lang, "Open Data Folder", "打开数据目录", "เปิดโฟลเดอร์ข้อมูล"),
        K::ViewLog => pick(lang, "View Log", "查看日志", "ดูบันทึก"),
        K::Quit => pick(lang, "Quit AgentEar", "退出 AgentEar", "ออกจาก AgentEar"),
        K::OpenSettings => pick(lang, "Settings…", "设置…", "การตั้งค่า…"),
        K::SettingsTitle => pick(lang, "AgentEar Settings", "AgentEar 设置", "การตั้งค่า AgentEar"),
        K::LaunchAtLogin => pick(
            lang,
            "Launch at Login",
            "开机自动启动",
            "เปิดอัตโนมัติเมื่อเข้าระบบ",
        ),
        K::RecordCue => pick(
            lang,
            "Recording Sounds (beep on start / stop)",
            "录音提示音（开始 / 结束时嘟一声）",
            "เสียงแจ้งเตือนการอัด (เริ่ม / หยุด)",
        ),
        K::RecordLimitSection => pick(
            lang,
            "Recording limit (default 5 min)",
            "录音上限（默认 5 分钟）",
            "จำกัดเวลาอัด (ค่าเริ่มต้น 5 นาที)",
        ),
        K::RecordLimit5 => pick(lang, "5 min (default)", "5 分钟（默认）", "5 นาที (ค่าเริ่มต้น)"),
        K::RecordLimit10 => pick(lang, "10 min", "10 分钟", "10 นาที"),
        K::RecordLimit15 => pick(lang, "15 min", "15 分钟", "15 นาที"),
        K::Agent24Connect => pick(lang, "Connect to Agent24", "连接 Agent24", "เชื่อมต่อ Agent24"),
        K::Agent24Disconnect => pick(lang, "Disconnect from Agent24", "断开 Agent24", "ยกเลิกการเชื่อมต่อ Agent24"),
        K::ResumeStandalone => pick(
            lang,
            "Resume Standalone Mode",
            "恢复独立模式",
            "กลับสู่โหมดใช้งานเดี่ยว",
        ),
        K::AsrEngineSection => pick(lang, "Speech recognition", "语音识别", "การรู้จำเสียง"),
        K::AsrEngineSenseVoice => pick(
            lang,
            "SenseVoice (built-in, default)",
            "SenseVoice（随包 · 默认）",
            "SenseVoice (ในตัว · ค่าเริ่มต้น)",
        ),
        K::Qwen3Resident => pick(
            lang,
            "Qwen3-ASR: Keep Loaded (≈1.6 s faster, uses 1–2.5 GB RAM)",
            "Qwen3-ASR 常驻（每句快约 1.6 秒，多占 1–2.5 GB 内存）",
            "Qwen3-ASR: โหลดค้างไว้ (เร็วขึ้น ≈1.6 วิ ใช้ RAM 1–2.5 GB)",
        ),
        // 声纹口令菜单（PR3）。定位是防混淆不是安全认证——文案里不许出现「安全」「认证」。
        K::VpSection => pick(lang, "Voice Passcode", "声纹口令", "รหัสผ่านเสียง"),
        K::VpEnroll => pick(lang, "Enroll Voiceprint", "录入声纹", "บันทึกลายเสียง"),
        K::VpModelDownloading => pick(
            lang,
            "Downloading voice model…",
            "声纹模型下载中…",
            "กำลังดาวน์โหลดโมเดลเสียง…",
        ),
        K::VpVerifyOnce => pick(lang, "Verify Once", "验证一次", "ตรวจสอบครั้งเดียว"),
        K::VpVerifyNeedsProfile => pick(
            lang,
            "Verify Once (enroll first)",
            "验证一次（先录入声纹）",
            "ตรวจสอบครั้งเดียว (บันทึกลายเสียงก่อน)",
        ),
        K::VpVerifyNeedsRule => pick(
            lang,
            "Verify Once (set a rule first)",
            "验证一次（先设置规则）",
            "ตรวจสอบครั้งเดียว (ตั้งกฎก่อน)",
        ),
        K::VpSetRule => pick(lang, "Set Passcode Rule…", "设置口令规则…", "ตั้งกฎรหัสผ่าน…"),
        K::VpConfirmToggle => pick(
            lang,
            "Confirm outward actions by voice",
            "向外动作用口令确认",
            "ยืนยันการกระทำที่ส่งออกด้วยเสียง",
        ),
        K::VpDelete => pick(lang, "Delete Voiceprint", "删除声纹", "ลบลายเสียง"),
        K::BriefingVoiceSection => pick(lang, "Briefing Voice", "播报声音", "เสียงสรุปข่าว"),
        K::BriefingVoiceMelo => pick(
            lang,
            "MeloTTS female (default, lightweight)",
            "MeloTTS 女声（默认，轻量）",
            "MeloTTS เสียงผู้หญิง (ค่าเริ่มต้น เบา)",
        ),
        K::BriefingVoiceVoxCpm2 => pick(
            lang,
            "VoxCPM2 (better voice, dialects)",
            "VoxCPM2（音色更好，可选方言）",
            "VoxCPM2 (เสียงดีกว่า เลือกสำเนียงได้)",
        ),
        K::RateSection => pick(lang, "Speed", "语速", "ความเร็วเสียง"),
        K::ToneIgnoredByDialect => pick(
            lang,
            " (no effect with a dialect)",
            "（选了方言时不生效）",
            " (ไม่มีผลเมื่อเลือกสำเนียงท้องถิ่น)",
        ),
        K::DialectNeedsOrnith => pick(
            lang,
            "Needs the understanding model (Ornith 9B) running, otherwise read as Mandarin",
            "需要理解层模型（Ornith 9B）在跑，否则按普通话念",
            "ต้องเปิดโมเดลเข้าใจภาษา (Ornith 9B) ไว้ ไม่เช่นนั้นจะอ่านเป็นจีนกลาง",
        ),
        K::MeloSpeechNote => pick(
            lang,
            "Briefings use MeloTTS: voice / dialect / tone don't apply, speed does",
            "播报用 MeloTTS 时：音色 / 方言 / 语气不生效，语速生效",
            "การอ่านสรุปใช้ MeloTTS: เสียง / สำเนียง / โทนไม่มีผล ความเร็วมีผล",
        ),
    }
}

// —— 带参数的文案 ——
//
// 这些不能走 `t()`：占位符的个数和类型得由编译器管住。每个都单独一个
// 函数，签名里写死参数，比在调用点随手 `format!` 安全。

/// `■ 停止录音（已录 12s）`
pub fn stop_recording(lang: Lang, secs: u32) -> String {
    match lang {
        Lang::En => format!("■ Stop Recording ({secs}s)"),
        Lang::Zh => format!("■ 停止录音（已录 {secs}s）"),
        Lang::Th => format!("■ หยุดบันทึก ({secs} วินาที)"),
    }
}

/// `系统默认（MacBook Pro麦克风）`
pub fn system_default_device(lang: Lang, name: &str) -> String {
    match lang {
        Lang::En => format!("System Default ({name})"),
        Lang::Zh => format!("系统默认（{name}）"),
        Lang::Th => format!("ค่าเริ่มต้นของระบบ ({name})"),
    }
}

/// 「声纹口令」子菜单标题，带状态后缀：未录入 / 已录入 / 已录入且开着口令确认。
/// `confirm_on` 优先级最高——开关开着时一眼看出「确认中」。
pub fn vp_section_title(lang: Lang, enrolled: bool, confirm_on: bool) -> String {
    let base = t(lang, Key::VpSection);
    let suffix = match (enrolled, confirm_on) {
        (true, true) => pick(lang, " ✓confirming", " ✓确认中", " ✓กำลังยืนยัน"),
        (true, false) => pick(lang, " (enrolled)", "（已录入）", " (บันทึกแล้ว)"),
        (false, _) => pick(lang, " (not enrolled)", "（未录入）", " (ยังไม่บันทึก)"),
    };
    format!("{base}{suffix}")
}

/// 识别语言菜单里的泰语那一项。
///
/// 它比别的菜单项复杂，因为**模型是按需下载的**，同一个菜单项在不同时刻
/// 代表四件不同的事：可以直接用 / 点了会开始下 574 MB / 正在下 / 下失败了。
/// 把状态写进标题，用户不用去别处找进度。
///
/// 语言名本身永远是 `ไทย`（endonym），后缀才翻译——和界面语言菜单同一个
/// 道理：用户靠认出自己的语言名找到它。
pub fn thai_option(lang: Lang, state: crate::download::State) -> String {
    use crate::download::State as S;
    let th = Lang::Th.endonym();
    match state {
        S::Ready => th.to_string(),
        // 体积写死在文案里：574 MB 是真实要下的字节数，
        // 用户在点之前就该知道代价，尤其是用手机热点的时候。
        S::Absent => match lang {
            Lang::En => format!("{th} — download 574 MB"),
            Lang::Zh => format!("{th} —— 需下载 574 MB"),
            Lang::Th => format!("{th} — ดาวน์โหลด 574 MB"),
        },
        // 「验证中」和「下载中」要分开说：进度条走到 100% 之后还要
        // 加载一次模型，那几秒里显示「下载中 100%」会让人以为卡住了。
        S::Verifying => match lang {
            Lang::En => format!("{th} — verifying…"),
            Lang::Zh => format!("{th} —— 验证中……"),
            Lang::Th => format!("{th} — กำลังตรวจสอบ…"),
        },
        S::Downloading(pct) => match lang {
            Lang::En => format!("{th} — downloading {pct}%"),
            Lang::Zh => format!("{th} —— 下载中 {pct}%"),
            Lang::Th => format!("{th} — กำลังดาวน์โหลด {pct}%"),
        },
        // 失败必须带上**原因**和**能再点一次**这两条信息。
        // 只说「失败」的话，用户既不知道是自己没网还是服务器挂了，
        // 也不知道还能不能重试。
        S::Failed(f) => match lang {
            Lang::En => format!("{th} — failed ({}), click to retry", fail_reason(lang, f)),
            Lang::Zh => format!("{th} —— 失败（{}），点击重试", fail_reason(lang, f)),
            Lang::Th => format!("{th} — ล้มเหลว ({}) แตะเพื่อลองใหม่", fail_reason(lang, f)),
        },
    }
}

/// 「语音识别」下拉框里 Qwen3 的一项：名字 + 体积（没装时写明要下载）。
pub fn qwen3_engine_option(lang: Lang, label: &str, mb: u64, ready: bool) -> String {
    if ready {
        return label.to_string();
    }
    match lang {
        Lang::En => format!("{label} — download {mb} MB"),
        Lang::Zh => format!("{label}（需下载 {mb} MB）"),
        Lang::Th => format!("{label} — ดาวน์โหลด {mb} MB"),
    }
}

/// 设置窗口里每个 Qwen3 模型那一行的状态文字。
///
/// `bytes`：下载中时的（已下, 总共）。**写字节数而不只是百分比**：
/// 2.5 GB 的下载在慢网上要很久，「312 / 2468 MB」比「12%」更能让人判断要不要等。
pub fn qwen3_status(
    lang: Lang,
    label: &str,
    mb: u64,
    state: crate::download::State,
    bytes: Option<(u64, u64)>,
) -> String {
    use crate::download::State as S;
    match state {
        S::Ready => match lang {
            Lang::En => format!("{label} ({mb} MB) — installed"),
            Lang::Zh => format!("{label}（{mb} MB）—— 已安装"),
            Lang::Th => format!("{label} ({mb} MB) — ติดตั้งแล้ว"),
        },
        S::Absent => match lang {
            Lang::En => format!("{label} ({mb} MB) — not downloaded"),
            Lang::Zh => format!("{label}（{mb} MB）—— 未下载"),
            Lang::Th => format!("{label} ({mb} MB) — ยังไม่ได้ดาวน์โหลด"),
        },
        S::Downloading(pct) => {
            let (done, total) = bytes
                .map(|(a, b)| (a / 1_000_000, b / 1_000_000))
                .unwrap_or((0, 0));
            match lang {
                Lang::En => format!("{label} — downloading {pct}% ({done} / {total} MB)"),
                Lang::Zh => format!("{label} —— 下载中 {pct}%（{done} / {total} MB）"),
                Lang::Th => format!("{label} — กำลังดาวน์โหลด {pct}% ({done} / {total} MB)"),
            }
        }
        S::Verifying => match lang {
            Lang::En => format!("{label} — verifying (checksum + offline test)…"),
            Lang::Zh => format!("{label} —— 校验中（sha + 断网试跑）……"),
            Lang::Th => format!("{label} — กำลังตรวจสอบ…"),
        },
        S::Failed(crate::download::Fail::Cancelled) => match lang {
            Lang::En => format!("{label} — paused (downloaded part kept)"),
            Lang::Zh => format!("{label} —— 已取消（已下的部分保留）"),
            Lang::Th => format!("{label} — หยุดแล้ว (เก็บส่วนที่โหลดไว้)"),
        },
        S::Failed(f) => match lang {
            Lang::En => format!("{label} — failed ({}), see log", fail_reason(lang, f)),
            Lang::Zh => format!("{label} —— 失败（{}），详情看日志", fail_reason(lang, f)),
            Lang::Th => format!("{label} — ล้มเหลว ({})", fail_reason(lang, f)),
        },
    }
}

/// 那一行右边按钮的文字。`None` = 不需要按钮（已安装）。
pub fn qwen3_button(lang: Lang, state: crate::download::State) -> Option<&'static str> {
    use crate::download::{Fail, State as S};
    match state {
        S::Ready => None,
        S::Absent => Some(pick(lang, "Download", "下载", "ดาวน์โหลด")),
        S::Downloading(_) => Some(pick(lang, "Cancel", "取消", "ยกเลิก")),
        // 校验只要几秒到十几秒，中途打断没意义（也不安全：冒烟跑在子进程里）
        S::Verifying => Some(pick(lang, "Wait…", "请稍候", "รอสักครู่")),
        S::Failed(Fail::Cancelled) => Some(pick(lang, "Resume", "继续下载", "ดาวน์โหลดต่อ")),
        S::Failed(_) => Some(pick(lang, "Retry", "重试", "ลองใหม่")),
    }
}

/// 设置窗口「播报声音」那一行的状态文字：MeloTTS 未下载 / 下载中 x% / 已安装。
///
/// 和 `qwen3_status` 同一个道理：状态要写进一行让用户不用去别处找进度；
/// 「下载中」必须带百分比，「验证中」和「下载中」分开说（100% 之后还要加载一次）。
pub fn briefing_melo_status(lang: Lang, state: crate::download::State) -> String {
    use crate::download::State as S;
    match state {
        S::Ready => match lang {
            Lang::En => "MeloTTS — installed".to_string(),
            Lang::Zh => "MeloTTS —— 已安装".to_string(),
            Lang::Th => "MeloTTS — ติดตั้งแล้ว".to_string(),
        },
        S::Absent => match lang {
            Lang::En => "MeloTTS — not downloaded".to_string(),
            Lang::Zh => "MeloTTS —— 未下载".to_string(),
            Lang::Th => "MeloTTS — ยังไม่ได้ดาวน์โหลด".to_string(),
        },
        S::Downloading(pct) => match lang {
            Lang::En => format!("MeloTTS — downloading {pct}%"),
            Lang::Zh => format!("MeloTTS —— 下载中 {pct}%"),
            Lang::Th => format!("MeloTTS — กำลังดาวน์โหลด {pct}%"),
        },
        S::Verifying => match lang {
            Lang::En => "MeloTTS — verifying…".to_string(),
            Lang::Zh => "MeloTTS —— 校验中……".to_string(),
            Lang::Th => "MeloTTS — กำลังตรวจสอบ…".to_string(),
        },
        S::Failed(f) => match lang {
            Lang::En => format!("MeloTTS — failed ({}), see log", fail_reason(lang, f)),
            Lang::Zh => format!("MeloTTS —— 失败（{}），详情看日志", fail_reason(lang, f)),
            Lang::Th => format!("MeloTTS — ล้มเหลว ({})", fail_reason(lang, f)),
        },
    }
}

/// 设置窗口「播报声音」状态行右边按钮的文字。`None` = 不显示按钮。
///
/// 照 Qwen3 那几行的规矩，但 MeloTTS 下载中不给「取消」（状态行里百分比已经
/// 说明在下，按钮只在「能发起动作」时出现）：未下载 → 下载，失败 → 重试，
/// 下载中 / 校验中 / 已安装 → 不显示。
pub fn briefing_melo_button(lang: Lang, state: crate::download::State) -> Option<&'static str> {
    use crate::download::State as S;
    match state {
        S::Absent => Some(pick(lang, "Download", "下载", "ดาวน์โหลด")),
        S::Failed(_) => Some(pick(lang, "Retry", "重试", "ลองใหม่")),
        S::Downloading(_) | S::Verifying | S::Ready => None,
    }
}

fn fail_reason(lang: Lang, f: crate::download::Fail) -> &'static str {
    use crate::download::Fail as F;
    match f {
        F::Network => pick(lang, "network", "网络", "เครือข่าย"),
        F::Checksum => pick(lang, "checksum", "校验不符", "ตรวจสอบไม่ผ่าน"),
        F::Disk => pick(lang, "disk full", "磁盘不足", "พื้นที่ไม่พอ"),
        F::Busy => pick(lang, "already running", "已在下载", "กำลังดาวน์โหลดอยู่"),
        F::Io => pick(lang, "file error", "文件错误", "ไฟล์ผิดพลาด"),
        F::Cancelled => pick(lang, "cancelled", "已取消", "ยกเลิกแล้ว"),
    }
}

// —— 自更新菜单（`update.rs`）。App Store 版整个功能编译掉，这几条一起去掉。 ——

/// 菜单「检查更新」那一项，标题带上一次手动检查的结果。
#[cfg(not(feature = "app-store"))]
pub fn update_check_item(lang: Lang, phase: &crate::update::Phase, current: &str) -> String {
    use crate::update::Phase as P;
    match phase {
        P::Checking => pick(lang, "Checking for Updates…", "正在检查更新…", "กำลังตรวจหาอัปเดต…").to_string(),
        P::UpToDate => match lang {
            Lang::En => format!("Up to Date (v{current})"),
            Lang::Zh => format!("已是最新（v{current}）"),
            Lang::Th => format!("เป็นเวอร์ชันล่าสุดแล้ว (v{current})"),
        },
        P::CheckFailed => pick(
            lang,
            "Check for Updates (last check failed, click to retry)",
            "检查更新（上次没查到，点此重试）",
            "ตรวจหาอัปเดต (ครั้งก่อนล้มเหลว แตะเพื่อลองใหม่)",
        )
        .to_string(),
        P::Idle | P::Available | P::Installing | P::Failed(_) => {
            pick(lang, "Check for Updates", "检查更新", "ตรวจหาอัปเดต").to_string()
        }
    }
}

/// 菜单「更新到 vX.Y.Z」那一项。`can_self_update = false` 时点了只打开下载页。
#[cfg(not(feature = "app-store"))]
pub fn update_install_item(lang: Lang, phase: &crate::update::Phase, version: &str, can_self_update: bool) -> String {
    use crate::update::Phase as P;
    match phase {
        P::Installing => match lang {
            Lang::En => format!("Updating to v{version}…"),
            Lang::Zh => format!("正在更新到 v{version}…"),
            Lang::Th => format!("กำลังอัปเดตเป็น v{version}…"),
        },
        P::Failed(why) => {
            let r = update_fail_reason(lang, *why);
            match lang {
                Lang::En => format!("Update failed ({r}) — retry v{version}"),
                Lang::Zh => format!("更新失败（{r}），点此重试 v{version}"),
                Lang::Th => format!("อัปเดตล้มเหลว ({r}) — ลองใหม่ v{version}"),
            }
        }
        _ if !can_self_update => match lang {
            Lang::En => format!("v{version} available (open download page)"),
            Lang::Zh => format!("有新版本 v{version}（打开下载页）"),
            Lang::Th => format!("มีเวอร์ชันใหม่ v{version} (เปิดหน้าดาวน์โหลด)"),
        },
        _ => match lang {
            Lang::En => format!("Update to v{version}"),
            Lang::Zh => format!("更新到 v{version}"),
            Lang::Th => format!("อัปเดตเป็น v{version}"),
        },
    }
}

/// 当前包不是正式签名时，「更新到 vX」后面追加的提示（TCC 授权要重新勾一次）。
#[cfg(not(feature = "app-store"))]
pub fn update_relogin_hint(lang: Lang) -> &'static str {
    pick(
        lang,
        " — re-enable in Accessibility afterwards",
        "（更新后需到辅助功能里重新勾一次）",
        " (หลังอัปเดตต้องเปิดสิทธิ์ช่วยการเข้าถึงอีกครั้ง)",
    )
}

#[cfg(not(feature = "app-store"))]
fn update_fail_reason(lang: Lang, f: crate::update::FailReason) -> &'static str {
    use crate::update::FailReason as F;
    match f {
        F::Network => pick(lang, "network", "网络", "เครือข่าย"),
        F::NoAsset => pick(lang, "no verifiable package", "没有可校验的安装包", "ไม่มีแพ็กเกจที่ตรวจสอบได้"),
        F::Checksum => pick(lang, "checksum", "校验不符", "ตรวจสอบไม่ผ่าน"),
        F::Disk => pick(lang, "disk full", "磁盘不足", "พื้นที่ไม่พอ"),
        F::BadArchive => pick(lang, "bad archive", "安装包内容不对", "แพ็กเกจไม่ถูกต้อง"),
        F::Signature => pick(lang, "signature", "签名不对", "ลายเซ็นไม่ถูกต้อง"),
        F::TeamId => pick(lang, "wrong developer", "开发者不符", "ผู้พัฒนาไม่ตรงกัน"),
        F::BundleId => pick(lang, "wrong app id", "应用标识不符", "รหัสแอปไม่ตรงกัน"),
        F::Version => pick(lang, "version mismatch", "版本不符", "เวอร์ชันไม่ตรงกัน"),
        F::Notarization => pick(lang, "not notarized", "未经公证", "ยังไม่ผ่านการรับรอง"),
        F::Replace => pick(lang, "replace failed, rolled back", "替换失败，已回滚", "แทนที่ไม่สำเร็จ ย้อนกลับแล้ว"),
        F::Io => pick(lang, "file error", "文件错误", "ไฟล์ผิดพลาด"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_KEYS: [Key; 61] = [
        Key::TranslateSection,
        Key::TranslateOff,
        Key::TranslateEn,
        Key::TranslateZh,
        Key::TranslateTh,
        Key::AsrEngineSection,
        Key::AsrEngineSenseVoice,
        Key::Qwen3Resident,
        Key::StartRecording,
        Key::Transcribing,
        Key::TitleTranscribing,
        Key::TriggerSection,
        Key::TriggerRightCommand,
        Key::TriggerRightCommandNoPerm,
        Key::TriggerCtrlShiftR,
        Key::InputDeviceSection,
        Key::AutoPaste,
        Key::RetentionSection,
        Key::Retention7,
        Key::Retention30,
        Key::Retention90,
        Key::RetentionNever,
        Key::LanguageSection,
        Key::AsrLangSection,
        Key::AsrLangAuto,
        Key::CorrectTerms,
        Key::CorrectTermsOffline,
        Key::OpenTerms,
        Key::SidecarUp,
        Key::SidecarDown,
        Key::SidecarWrongService,
        Key::OpenDataDir,
        Key::ViewLog,
        Key::Quit,
        Key::OpenSettings,
        Key::SettingsTitle,
        Key::LaunchAtLogin,
        Key::RecordCue,
        Key::RecordLimitSection,
        Key::RecordLimit5,
        Key::RecordLimit10,
        Key::RecordLimit15,
        Key::Agent24Connect,
        Key::Agent24Disconnect,
        Key::ResumeStandalone,
        Key::VpSection,
        Key::VpEnroll,
        Key::VpModelDownloading,
        Key::VpVerifyOnce,
        Key::VpVerifyNeedsProfile,
        Key::VpVerifyNeedsRule,
        Key::VpSetRule,
        Key::VpConfirmToggle,
        Key::VpDelete,
        Key::BriefingVoiceSection,
        Key::BriefingVoiceMelo,
        Key::BriefingVoiceVoxCpm2,
        Key::RateSection,
        Key::ToneIgnoredByDialect,
        Key::MeloSpeechNote,
        Key::DialectNeedsOrnith,
    ];

    /// 每个状态、每种语言都有字，且按钮文字和状态对得上
    /// （下载中必须是「取消」，已安装不给按钮）。
    #[test]
    fn qwen3_status_and_button_cover_every_state() {
        use crate::download::{Fail, State as S};
        let states = [
            S::Absent,
            S::Downloading(42),
            S::Verifying,
            S::Ready,
            S::Failed(Fail::Network),
            S::Failed(Fail::Cancelled),
        ];
        for lang in Lang::ALL {
            for st in states {
                let line = qwen3_status(lang, "Qwen3-ASR 0.6B", 713, st, Some((300_000_000, 713_000_000)));
                assert!(line.contains("Qwen3-ASR 0.6B"), "{lang:?}/{st:?}: {line}");
            }
            assert_eq!(qwen3_button(lang, S::Ready), None, "装好了不给按钮");
            assert_eq!(qwen3_button(lang, S::Downloading(1)), Some(pick(lang, "Cancel", "取消", "ยกเลิก")));
            let dl = qwen3_status(lang, "X", 1, S::Downloading(42), Some((300_000_000, 713_000_000)));
            assert!(dl.contains("300") && dl.contains("713"), "下载中要写字节数：{dl}");
        }
    }

    #[cfg(not(feature = "app-store"))]
    #[test]
    fn update_menu_texts_cover_every_phase_and_language() {
        use crate::update::{FailReason as F, Phase as P};
        let reasons = [
            F::Network, F::NoAsset, F::Checksum, F::Disk, F::BadArchive, F::Signature,
            F::TeamId, F::BundleId, F::Version, F::Notarization, F::Replace, F::Io,
        ];
        let mut phases = vec![P::Idle, P::Checking, P::UpToDate, P::CheckFailed, P::Available, P::Installing];
        phases.extend(reasons.iter().map(|r| P::Failed(*r)));
        for lang in Lang::ALL {
            for p in &phases {
                assert!(!update_check_item(lang, p, "0.33.0").is_empty());
                for can in [true, false] {
                    let s = update_install_item(lang, p, "0.34.0", can);
                    assert!(s.contains("v0.34.0"), "{lang:?}/{p:?}: {s}");
                }
            }
            assert!(update_check_item(lang, &P::UpToDate, "0.33.0").contains("v0.33.0"));
            if lang != Lang::En {
                assert_ne!(update_relogin_hint(lang), update_relogin_hint(Lang::En));
            }
            for r in reasons {
                if lang != Lang::En {
                    assert_ne!(update_fail_reason(lang, r), update_fail_reason(Lang::En, r), "{lang:?}/{r:?} 漏翻");
                }
            }
        }
        // 能就地更新 vs 只能开下载页，文案必须看得出区别
        assert_ne!(
            update_install_item(Lang::Zh, &P::Available, "0.34.0", true),
            update_install_item(Lang::Zh, &P::Available, "0.34.0", false)
        );
    }

    #[test]
    fn nothing_is_empty() {
        for lang in Lang::ALL {
            for key in ALL_KEYS {
                assert!(!t(lang, key).is_empty(), "{lang:?}/{key:?} 是空串");
            }
        }
    }

    /// 抓「漏翻译时直接把英文粘过去」——编译器管不了这个。
    /// 键名和纯符号是合法的例外。
    #[test]
    fn translations_differ_from_english() {
        const SAME_ON_PURPOSE: [Key; 1] = [Key::TriggerCtrlShiftR];
        for key in ALL_KEYS {
            if SAME_ON_PURPOSE.contains(&key) {
                continue;
            }
            for lang in [Lang::Zh, Lang::Th] {
                assert_ne!(
                    t(lang, key),
                    t(Lang::En, key),
                    "{lang:?} 的 {key:?} 和英文一模一样，八成是漏翻了"
                );
            }
        }
    }

    /// 泰文文案必须真的含泰文字符，防止误填成拉丁转写。
    #[test]
    fn thai_is_actually_thai() {
        const NO_THAI_SCRIPT: [Key; 1] = [Key::TriggerCtrlShiftR];
        for key in ALL_KEYS {
            if NO_THAI_SCRIPT.contains(&key) {
                continue;
            }
            let s = t(Lang::Th, key);
            assert!(
                s.chars().any(|c| matches!(c as u32, 0x0E00..=0x0E7F)),
                "{key:?} 的泰文文案里没有泰文字符: {s:?}"
            );
        }
    }

    /// 带参数的文案，占位符必须真的被替换掉。
    #[test]
    fn formatted_strings_substitute() {
        for lang in Lang::ALL {
            assert!(stop_recording(lang, 12).contains("12"), "{lang:?} 丢了秒数");
            let d = system_default_device(lang, "MacBook Pro麦克风");
            assert!(d.contains("MacBook Pro麦克风"), "{lang:?} 丢了设备名");
        }
    }

    /// 泰语菜单项的四种状态都得能读，且**都带得上语言名**。
    ///
    /// 漏掉语言名是很容易犯的错：写成「下载中 42%」，用户在菜单里
    /// 就不知道这是在下什么。
    #[test]
    fn thai_option_covers_every_state() {
        use crate::download::{Fail, State};
        let states = [
            State::Ready,
            State::Absent,
            State::Downloading(42),
            State::Verifying,
            State::Failed(Fail::Network),
            State::Failed(Fail::Checksum),
            State::Failed(Fail::Disk),
            State::Failed(Fail::Busy),
            State::Failed(Fail::Io),
        ];
        for lang in Lang::ALL {
            for st in states {
                let s = thai_option(lang, st);
                assert!(s.contains("ไทย"), "{lang:?}/{st:?} 丢了语言名: {s:?}");
                assert!(!s.is_empty());
            }
            assert!(
                thai_option(lang, State::Downloading(42)).contains("42"),
                "{lang:?} 丢了百分比"
            );
        }
    }

    /// 「播报声音」状态行：三种要求的状态（未下载 / 下载中 x% / 已安装）每种语言都得有，
    /// 且下载中必须带上百分比。
    #[test]
    fn briefing_melo_status_covers_every_state() {
        use crate::download::{Fail, State};
        let states = [
            State::Absent,
            State::Downloading(42),
            State::Verifying,
            State::Ready,
            State::Failed(Fail::Network),
            State::Failed(Fail::Cancelled),
        ];
        for lang in Lang::ALL {
            for st in states {
                let s = briefing_melo_status(lang, st);
                assert!(s.contains("MeloTTS"), "{lang:?}/{st:?} 丢了引擎名: {s:?}");
                assert!(!s.is_empty());
            }
            assert!(
                briefing_melo_status(lang, State::Downloading(42)).contains("42"),
                "{lang:?} 丢了百分比"
            );
        }
        assert!(briefing_melo_status(Lang::Zh, State::Absent).contains("未下载"));
        assert!(briefing_melo_status(Lang::Zh, State::Downloading(7)).contains("下载中 7%"));
        assert!(briefing_melo_status(Lang::Zh, State::Ready).contains("已安装"));
        assert!(briefing_melo_status(Lang::En, State::Absent).contains("not downloaded"));
        assert!(briefing_melo_status(Lang::En, State::Downloading(7)).contains("downloading 7%"));
        assert!(briefing_melo_status(Lang::En, State::Ready).contains("installed"));
    }

    /// 「播报声音」状态行右边的按钮：未下载 → 下载，失败 → 重试，
    /// 下载中 / 校验中 / 已安装 → 不显示。三种语言都钉住。
    #[test]
    fn briefing_melo_button_covers_every_state() {
        use crate::download::{Fail, State};
        let states = [
            State::Absent,
            State::Downloading(42),
            State::Verifying,
            State::Ready,
            State::Failed(Fail::Network),
            State::Failed(Fail::Cancelled),
        ];
        for lang in Lang::ALL {
            for st in states {
                // 纯函数不 panic、状态全覆盖即可
                let _ = briefing_melo_button(lang, st);
            }
            assert_eq!(
                briefing_melo_button(lang, State::Absent),
                Some(pick(lang, "Download", "下载", "ดาวน์โหลด")),
                "{lang:?} 未下载给下载按钮"
            );
            assert_eq!(
                briefing_melo_button(lang, State::Failed(Fail::Network)),
                Some(pick(lang, "Retry", "重试", "ลองใหม่")),
                "{lang:?} 失败给重试按钮"
            );
            assert_eq!(
                briefing_melo_button(lang, State::Failed(Fail::Cancelled)),
                Some(pick(lang, "Retry", "重试", "ลองใหม่")),
                "{lang:?} 取消也算失败，给重试"
            );
            assert_eq!(briefing_melo_button(lang, State::Downloading(1)), None, "{lang:?} 下载中不显示");
            assert_eq!(briefing_melo_button(lang, State::Verifying), None, "{lang:?} 校验中不显示");
            assert_eq!(briefing_melo_button(lang, State::Ready), None, "{lang:?} 已安装不显示");
        }
        assert_eq!(briefing_melo_button(Lang::Zh, State::Absent), Some("下载"));
        assert_eq!(briefing_melo_button(Lang::Zh, State::Failed(Fail::Io)), Some("重试"));
        assert_eq!(briefing_melo_button(Lang::En, State::Absent), Some("Download"));
        assert_eq!(briefing_melo_button(Lang::En, State::Failed(Fail::Disk)), Some("Retry"));
    }

    /// 设置里要写明默认是 5 分钟。10 分钟和 15 分钟不能也标成默认。
    #[test]
    fn record_limit_copy_says_five_minutes_is_the_default() {
        assert!(t(Lang::Zh, Key::RecordLimitSection).contains("默认"));
        assert!(t(Lang::Zh, Key::RecordLimit5).contains("默认"));
        assert!(t(Lang::En, Key::RecordLimitSection)
            .to_ascii_lowercase()
            .contains("default"));
        assert!(t(Lang::En, Key::RecordLimit5)
            .to_ascii_lowercase()
            .contains("default"));
        assert!(t(Lang::Th, Key::RecordLimitSection).contains("ค่าเริ่มต้น"));
        assert!(t(Lang::Th, Key::RecordLimit5).contains("ค่าเริ่มต้น"));
        for key in [Key::RecordLimit10, Key::RecordLimit15] {
            assert!(!t(Lang::Zh, key).contains("默认"), "{key:?}");
            assert!(!t(Lang::En, key).to_ascii_lowercase().contains("default"), "{key:?}");
            assert!(!t(Lang::Th, key).contains("ค่าเริ่มต้น"), "{key:?}");
        }
    }

    /// 「界面语言」和「识别语言」两个标题**不能一样**。
    ///
    /// 它们在菜单里上下挨着。文案撞了的话，用户点开一个发现是
    /// English/中文/ไทย，点开另一个发现是「自动/ไทย」，只能靠试。
    #[test]
    fn ui_and_asr_language_sections_are_distinguishable() {
        for lang in Lang::ALL {
            assert_ne!(
                t(lang, Key::LanguageSection),
                t(lang, Key::AsrLangSection),
                "{lang:?} 的界面语言和识别语言标题一模一样"
            );
        }
    }

    /// 语言名永远用它自己书写——英文界面下也得显示「中文」而不是 "Chinese"，
    /// 否则用户在一堆看不懂的字里找不到自己的语言。
    #[test]
    fn endonyms_are_self_written() {
        assert_eq!(Lang::Zh.endonym(), "中文");
        assert_eq!(Lang::Th.endonym(), "ไทย");
        assert_eq!(Lang::En.endonym(), "English");
    }

    #[test]
    fn default_is_english() {
        assert_eq!(Lang::default(), Lang::En);
    }
}
