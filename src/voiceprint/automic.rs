//! 声纹场景的「自动开麦」：录入声纹 / 验证一次 / 口令确认时，念完提示就自动开麦，
//! 说完自动停——不再要用户自己去按录音键（jason 真机反馈：交互断层）。
//!
//! 两件事：
//!
//! 1. **端点检测**（[`Endpointer`]，纯状态机，配合成 PCM 的真值表测试）：能量阈值判每一帧
//!    有没有声音；开口后连续静音 [`TRAILING_SILENCE_MS`] 停，一直没开口 [`NO_SPEECH_MS`] 停，
//!    总长 [`MAX_TOTAL_MS`] 封顶。
//! 2. **开麦请求**（[`post`] / [`take_ready`]）：提示念完之后才投递，`main.rs::worker`
//!    空闲时取走并开麦。只由这三个声纹场景投递，别的地方不碰。
//!
//! 定位同整个 `voiceprint` 模块：防混淆，不是安全措施。日志不写口令与转写内容。

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 采样率：录音器交给守护进程的就是 16 kHz 单声道 i16（`audio::Recorder::drain`）。
pub const RATE: u32 = 16_000;
/// 一帧 20 ms。
pub const FRAME_MS: u32 = 20;
const FRAME_SAMPLES: usize = (RATE * FRAME_MS / 1000) as usize;
/// 一帧的 RMS（i16 刻度）超过它算「有声音」。约 -38 dBFS：安静房间的底噪远低于它，
/// 正常音量对着笔记本麦克风说话远高于它。
pub const SPEECH_RMS: f32 = 400.0;
/// 连续这么多帧有声音才算「开口了」（60 ms）：挡掉键盘咔哒这类单帧尖峰。
pub const ONSET_FRAMES: u32 = 3;
/// 开麦后这段时间里的声音不算开口：开始提示音（≤ 200 ms）是在开麦之后才响的，
/// 会被麦克风收进来。这段同时用来估计底噪（见 [`NOISE_FACTOR`]）。
pub const IGNORE_LEAD_MS: u32 = 300;
/// 底噪自适应：开口阈值取 `max(SPEECH_RMS, 底噪 × NOISE_FACTOR)`。
///
/// 3 倍 ≈ 比底噪高 9.5 dB：持续的风扇 / 空调 / 外放残响不会被当成开口（否则一直「在说」，
/// 吃满 8 s 封顶，把噪声收成录入样本），而正常说话通常比室内底噪高 15–30 dB，仍过得去。
/// 底噪用前 300 ms 各帧 RMS 的**下四分位**：开始提示音（输入法一声 70 ms、对话两声 200 ms）
/// 也在这段里，取下四分位不会被它抬高。
pub const NOISE_FACTOR: f32 = 3.0;
/// 自适应阈值的上限（约 -27 dBFS）。用户一开麦就开口时，前 300 ms 里全是他的声音，
/// 「底噪」会被估成说话声本身，不封顶的话阈值高过说话声，整段都判成没开口。
/// 代价：底噪高于 `MAX_ADAPTIVE_RMS / NOISE_FACTOR`（≈ RMS 500）的环境只能抬到这个上限为止。
pub const MAX_ADAPTIVE_RMS: f32 = 1_500.0;
/// 交给声纹与 ASR 的那份 wav 从开口往前留的余量（只裁自动录音；raw 落盘保留全段）。
pub const TRIM_MARGIN_MS: u32 = 100;
/// 开口之后连续静音这么久就停。
pub const TRAILING_SILENCE_MS: u32 = 1_000;
/// 一直没开口，最多等这么久。
pub const NO_SPEECH_MS: u32 = 5_000;
/// 一次自动录音的总长上限。
pub const MAX_TOTAL_MS: u32 = 8_000;
/// 录入声纹：一段里「有效语音」（开口到最后一帧有声音）至少这么长才收。
pub const MIN_ENROLL_SPEECH_SECS: f32 = 1.5;
/// 录入声纹：一段太短时最多重录几次，之后结束本次录入。
pub const MAX_ENROLL_RETRIES: u8 = 2;
/// 开麦请求的有效期：对话回答还在播时先等着，超过这么久还没开成就作废。
pub const REQUEST_TTL: Duration = Duration::from_secs(30);

/// 为什么停。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// 开口之后静音够久。
    EndOfSpeech,
    /// 一直没开口。
    NoSpeech,
    /// 到了总长上限。
    MaxLength,
}

/// 每喂一次之后的判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Continue,
    Stop(StopReason),
}

/// 端点检测状态机。只吃 16 kHz i16，不碰麦克风；喂多少都行，内部按 20 ms 一帧切。
#[derive(Debug, Default)]
pub struct Endpointer {
    /// 还不够一帧的尾巴。
    partial: Vec<i16>,
    /// 已经处理的整帧数。
    frames: u32,
    /// 连续有声音的帧数（开口判定用）。
    voiced_run: u32,
    /// 开口那一帧（连续有声音的第一帧）。
    onset: Option<u32>,
    /// 最后一帧有声音的帧号（开口之后才记）。
    last_voiced: Option<u32>,
    stopped: Option<StopReason>,
    /// 前 300 ms 各帧的 RMS（估底噪用），估完清空。
    lead_rms: Vec<f32>,
    /// 当前开口阈值（RMS）。0 = 还没估底噪，按 [`SPEECH_RMS`]。
    threshold: f32,
}

fn ms_to_frames(ms: u32) -> u32 {
    ms / FRAME_MS
}

/// 一帧的 RMS（i16 刻度）。
pub fn frame_rms(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / frame.len() as f64).sqrt() as f32
}

impl Endpointer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂一段 PCM，返回判定。停了之后再喂，一直返回同一个 `Stop`。
    pub fn push(&mut self, pcm: &[i16]) -> Verdict {
        if let Some(r) = self.stopped {
            return Verdict::Stop(r);
        }
        self.partial.extend_from_slice(pcm);
        let mut start = 0;
        while self.partial.len() - start >= FRAME_SAMPLES {
            let rms = frame_rms(&self.partial[start..start + FRAME_SAMPLES]);
            start += FRAME_SAMPLES;
            if let Some(r) = self.step(rms) {
                self.stopped = Some(r);
                break;
            }
        }
        self.partial.drain(..start);
        match self.stopped {
            Some(r) => Verdict::Stop(r),
            None => Verdict::Continue,
        }
    }

    /// 当前开口阈值：`max(SPEECH_RMS, 底噪 × NOISE_FACTOR)`。
    pub fn threshold(&self) -> f32 {
        self.threshold.max(SPEECH_RMS)
    }

    /// 处理一帧。返回 Some = 该停了。
    fn step(&mut self, rms: f32) -> Option<StopReason> {
        let n = self.frames;
        self.frames += 1;
        let lead_frames = ms_to_frames(IGNORE_LEAD_MS);
        let in_lead = n < lead_frames;
        if in_lead {
            self.lead_rms.push(rms);
            if n + 1 == lead_frames {
                let mut v = std::mem::take(&mut self.lead_rms);
                v.sort_by(|a, b| a.total_cmp(b));
                let floor = v[v.len() / 4];
                self.threshold = (floor * NOISE_FACTOR).clamp(SPEECH_RMS, MAX_ADAPTIVE_RMS);
            }
        }
        let voiced = rms >= self.threshold();
        match self.onset {
            None => {
                if voiced && !in_lead {
                    self.voiced_run += 1;
                    if self.voiced_run >= ONSET_FRAMES {
                        self.onset = Some(n + 1 - ONSET_FRAMES);
                        self.last_voiced = Some(n);
                    }
                } else {
                    self.voiced_run = 0;
                }
            }
            Some(_) => {
                if voiced {
                    self.last_voiced = Some(n);
                }
            }
        }
        if self.frames >= ms_to_frames(MAX_TOTAL_MS) {
            return Some(StopReason::MaxLength);
        }
        match (self.onset, self.last_voiced) {
            (Some(_), Some(last)) if self.frames - 1 - last >= ms_to_frames(TRAILING_SILENCE_MS) => {
                Some(StopReason::EndOfSpeech)
            }
            (None, _) if self.frames >= ms_to_frames(NO_SPEECH_MS) => Some(StopReason::NoSpeech),
            _ => None,
        }
    }

    /// 有没有检测到开口。
    pub fn heard_speech(&self) -> bool {
        self.onset.is_some()
    }

    /// 开口时刻（秒，从开麦算起）。没开口为 None。
    pub fn onset_secs(&self) -> Option<f32> {
        self.onset.map(|f| f as f32 * FRAME_MS as f32 / 1000.0)
    }

    /// 有效语音时长：开口那一帧到最后一帧有声音（含）。没开口为 0。
    pub fn speech_secs(&self) -> f32 {
        match (self.onset, self.last_voiced) {
            (Some(a), Some(b)) => (b + 1 - a) as f32 * FRAME_MS as f32 / 1000.0,
            _ => 0.0,
        }
    }
}

// ------------------------------------------------- 开麦请求

/// 这次自动开麦是为了什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// 录入声纹第 `gen` 代的一段；`retries` = 这一段已经重录了几次。
    Enroll { gen: u64, retries: u8 },
    /// 验证一次（第 `gen` 代意图）。
    VerifyOnce { gen: u64 },
    /// 向外动作等口令确认：`target` = 念问句时等着的是**哪一条**（grok 复核 High 4）。
    /// 开麦前、口令门处理时都核对仍是这一条；换了就不开麦 / 不确认。
    Passphrase { target: Target },
}

/// 一条待确认的身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// 本地（独立模式）待确认的代数（`main.rs::stash_pending` 每放一条 +1）。
    Local(u64),
    /// 宿主 proposal 的序号（`host::awaiting_seq`）。
    Host(u64),
}

/// 交给声纹与 ASR 的 wav 从第几个采样开始：开口往前留 [`TRIM_MARGIN_MS`]，不早于 0。
pub fn trim_start_sample(onset_secs: f32) -> usize {
    let start = onset_secs - TRIM_MARGIN_MS as f32 / 1000.0;
    if start <= 0.0 {
        0
    } else {
        (start * RATE as f32).round() as usize
    }
}

/// 一次自动录音结束时的摘要，交给 `finish_recorded` 往下用。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Done {
    pub purpose: Purpose,
    /// None = 用户按录音键停的。
    pub reason: Option<StopReason>,
    pub heard_speech: bool,
    pub speech_secs: f32,
    /// 开口时刻（秒）；没开口为 None。用来裁掉开头的提示音段。
    pub onset_secs: Option<f32>,
}

struct Request {
    purpose: Purpose,
    deadline: Instant,
    /// 提示**开始念**时领的序号：后开始的提示更新。
    ticket: u64,
}

static TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 领一个请求序号（提示开始念之前领）。
pub fn ticket() -> u64 {
    TICKET.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

static REQUEST: Mutex<Option<Request>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Request>> {
    REQUEST.lock().unwrap_or_else(|e| e.into_inner())
}

/// 投递一次开麦请求（**提示念完之后**才调）。只留一条，按序号新的顶掉旧的：
/// 槽里已有更新的（提示开始得更晚）就不覆盖——两句提示叠着念时，先开始、后念完的
/// 那句不能把新一代的请求顶掉（grok 复核 High 4）。返回是否放进了槽。
pub fn post(ticket: u64, purpose: Purpose) -> bool {
    let mut slot = lock();
    if slot.as_ref().is_some_and(|r| r.ticket > ticket) {
        log::info!("更新的自动开麦请求已经在等，这条旧的不覆盖");
        return false;
    }
    *slot = Some(Request { purpose, deadline: Instant::now() + REQUEST_TTL, ticket });
    true
}

/// 有没有挂着的请求（测试与日志用）。
pub fn pending() -> Option<Purpose> {
    lock().as_ref().map(|r| r.purpose)
}

/// 作废挂着的请求（用户自己按了录音键 = 接管了）。
pub fn cancel() {
    *lock() = None;
}

/// worker 空闲时调：`busy` = 此刻不能开麦（对话回答正在播），请求留着等下一次；
/// 过期的当场作废。返回该开麦的那条。
pub fn take_ready(busy: bool) -> Option<Purpose> {
    let mut slot = lock();
    if slot.as_ref().is_some_and(|r| Instant::now() > r.deadline) {
        log::info!("自动开麦请求等了太久（回答一直在播），作废");
        *slot = None;
        return None;
    }
    if busy {
        return None;
    }
    slot.take().map(|r| r.purpose)
}

/// 先念提示、**念完**再投递开麦请求。`speak` 是阻塞的（念完才返回）——
/// 顺序反过来，提示会被录进这一段。拆成接受闭包的函数是为了测这个顺序。
///
/// `speak` 返回 false = 念的时候被用户按键打断了（用户自己在说），不投递。
pub fn prompt_then_post(speak: impl FnOnce() -> bool, purpose: Purpose) {
    let t = ticket();
    if speak() {
        post(t, purpose);
    }
}

/// 录入第 `n` 段的中文序数（一、二、三……，超过十就用阿拉伯数字）。
pub fn ordinal_zh(n: usize) -> String {
    const D: [&str; 11] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九", "十"];
    D.get(n).map(|s| s.to_string()).unwrap_or_else(|| n.to_string())
}

/// 测试间共用这把锁（请求槽是全局的）：与声纹意图共用 `session::test_guard`，
/// `main.rs` 里走守护进程接线、会投递请求的测试拿的也是它。拿锁时清掉意图与请求。
#[cfg(test)]
pub fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    crate::voiceprint::session::test_guard()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: Purpose = Purpose::Passphrase { target: Target::Local(1) };

    /// 合成 `ms` 毫秒的帧：`loud` = 有声音（正弦，RMS ≈ 2121），否则近乎静音（RMS ≈ 30）。
    fn pcm(ms: u32, loud: bool) -> Vec<i16> {
        let n = (RATE * ms / 1000) as usize;
        let amp = if loud { 3000.0 } else { 42.0 };
        (0..n).map(|i| ((i as f32 * 0.3).sin() * amp) as i16).collect()
    }

    /// 按 (毫秒, 有声) 序列逐 20 ms 喂，返回第一次停下时已喂的毫秒数与原因。
    fn run(script: &[(u32, bool)]) -> (u32, Option<StopReason>, Endpointer) {
        run_noisy(script, 0.0)
    }

    /// 同 `run`，每帧再叠一个幅度 `noise` 的持续底噪（另一个频率的正弦）。
    fn run_noisy(script: &[(u32, bool)], noise: f32) -> (u32, Option<StopReason>, Endpointer) {
        let mut ep = Endpointer::new();
        let mut fed = 0;
        for &(ms, loud) in script {
            for _ in 0..ms / FRAME_MS {
                fed += FRAME_MS;
                let frame: Vec<i16> = pcm(FRAME_MS, loud)
                    .iter()
                    .enumerate()
                    .map(|(i, &x)| (x as f32 + (i as f32 * 0.07).sin() * noise) as i16)
                    .collect();
                if let Verdict::Stop(r) = ep.push(&frame) {
                    return (fed, Some(r), ep);
                }
            }
        }
        (fed, None, ep)
    }

    #[test]
    fn rms_of_the_synthetic_frames_is_on_the_right_side_of_the_threshold() {
        assert!(frame_rms(&pcm(20, true)) > SPEECH_RMS);
        assert!(frame_rms(&pcm(20, false)) < SPEECH_RMS);
        assert_eq!(frame_rms(&[]), 0.0);
    }

    /// 真值表：每一行 = 一段合成录音 → 什么时候停、为什么停。
    #[test]
    fn endpointer_truth_table() {
        // (说明, 脚本, 期望停下的时刻 ms, 原因, 底噪幅度)
        type Case<'a> = (&'a str, &'a [(u32, bool)], u32, StopReason, f32);
        let cases: &[Case] = &[
            ("全程静音：5 s 停", &[(9_000, false)], NO_SPEECH_MS, StopReason::NoSpeech, 0.0),
            ("0.5 s 后说 2 s，再静音：说完 1 s 停", &[(500, false), (2_000, true), (5_000, false)], 3_500, StopReason::EndOfSpeech, 0.0),
            ("一直在说（一开麦就开口）：8 s 封顶", &[(10_000, true)], MAX_TOTAL_MS, StopReason::MaxLength, 0.0),
            ("4.5 s 才开口：开口后不再受 5 s 限制", &[(4_500, false), (1_000, true), (3_000, false)], 6_500, StopReason::EndOfSpeech, 0.0),
            ("中间停顿 0.8 s 不算说完", &[(200, false), (1_000, true), (800, false), (1_000, true), (3_000, false)], 4_000, StopReason::EndOfSpeech, 0.0),
            ("开头 300 ms 的提示音不算开口", &[(200, true), (5_000, false)], NO_SPEECH_MS, StopReason::NoSpeech, 0.0),
            ("单帧尖峰不算开口", &[(400, false), (20, true), (100, false), (20, true), (5_000, false)], NO_SPEECH_MS, StopReason::NoSpeech, 0.0),
            // 持续底噪（RMS ≈ 600，高于固定阈值 400）：底噪自适应后不当成开口
            ("有持续底噪、没说话：5 s 停", &[(9_000, false)], NO_SPEECH_MS, StopReason::NoSpeech, 850.0),
            ("有持续底噪、说了 2 s：说完 1 s 停", &[(500, false), (2_000, true), (5_000, false)], 3_500, StopReason::EndOfSpeech, 850.0),
        ];
        for (name, script, at, reason, noise) in cases {
            let (fed, got, _) = run_noisy(script, *noise);
            assert_eq!(got, Some(*reason), "{name}");
            assert_eq!(fed, *at, "{name}：停下的时刻");
        }
    }

    #[test]
    fn speech_secs_spans_onset_to_last_voiced_frame() {
        let (_, _, ep) = run(&[(500, false), (2_000, true), (5_000, false)]);
        assert!(ep.heard_speech());
        assert!((ep.speech_secs() - 2.0).abs() < 0.001, "{}", ep.speech_secs());
        let (_, _, ep) = run(&[(500, false), (1_000, true), (500, false), (400, true), (3_000, false)]);
        assert!((ep.speech_secs() - 1.9).abs() < 0.001, "停顿算在有效语音里：{}", ep.speech_secs());
        let (_, _, ep) = run(&[(6_000, false)]);
        assert!(!ep.heard_speech());
        assert_eq!(ep.speech_secs(), 0.0);
    }

    #[test]
    fn feeding_in_odd_chunk_sizes_gives_the_same_answer() {
        let mut all = pcm(500, false);
        all.extend(pcm(2_000, true));
        all.extend(pcm(5_000, false));
        let mut ep = Endpointer::new();
        let mut fed = 0usize;
        let mut got = None;
        for chunk in all.chunks(317) {
            fed += chunk.len();
            if let Verdict::Stop(r) = ep.push(chunk) {
                got = Some(r);
                break;
            }
        }
        assert_eq!(got, Some(StopReason::EndOfSpeech));
        // 停在 3.5 s 所在的那一块里
        assert!((56_000..56_000 + 317).contains(&fed), "{fed}");
        assert_eq!(ep.push(&pcm(20, true)), Verdict::Stop(StopReason::EndOfSpeech), "停了之后一直报停");
    }

    #[test]
    fn requests_wait_while_busy_and_are_taken_once() {
        let _g = test_guard();
        assert_eq!(take_ready(false), None);
        post(ticket(), PASS);
        assert_eq!(take_ready(true), None, "回答在播：先不开");
        assert_eq!(pending(), Some(PASS), "请求留着");
        assert_eq!(take_ready(false), Some(PASS));
        assert_eq!(take_ready(false), None, "只开一次");
        post(ticket(), Purpose::VerifyOnce { gen: 1 });
        cancel();
        assert_eq!(take_ready(false), None, "用户自己按键：请求作废");
    }

    #[test]
    fn expired_requests_are_dropped() {
        let _g = test_guard();
        post(ticket(), PASS);
        lock().as_mut().unwrap().deadline = Instant::now() - Duration::from_secs(1);
        assert_eq!(take_ready(false), None);
        assert_eq!(pending(), None);
    }

    /// 提示念完才投递：念的时候请求槽必须还是空的。
    #[test]
    fn the_request_is_posted_only_after_the_prompt_finished() {
        let _g = test_guard();
        let mut seen_during_speak = Some(PASS);
        prompt_then_post(
            || {
                seen_during_speak = pending();
                true
            },
            Purpose::VerifyOnce { gen: 7 },
        );
        assert_eq!(seen_during_speak, None, "念提示期间不许已经在等开麦");
        assert_eq!(pending(), Some(Purpose::VerifyOnce { gen: 7 }));
        cancel();
        // 念的时候被按键打断：不投递
        prompt_then_post(|| false, PASS);
        assert_eq!(pending(), None, "提示被打断 = 用户接管，不自动开麦");
    }

    #[test]
    fn noise_floor_raises_the_threshold_but_not_below_the_fixed_one() {
        let (_, _, ep) = run(&[(400, false)]);
        assert_eq!(ep.threshold(), SPEECH_RMS, "安静：固定阈值");
        let (_, _, ep) = run_noisy(&[(400, false)], 850.0);
        assert_eq!(ep.threshold(), MAX_ADAPTIVE_RMS, "底噪 ×3 超过上限：取上限");
        let (_, _, ep) = run_noisy(&[(400, false)], 250.0);
        assert!(ep.threshold() > 450.0 && ep.threshold() < 560.0, "底噪 ×3：{}", ep.threshold());
        // 一开麦就在说：阈值封顶，不会高过说话声
        let (_, _, ep) = run(&[(400, true)]);
        assert_eq!(ep.threshold(), MAX_ADAPTIVE_RMS);
        // 开头提示音（前 200 ms 很响）不抬高底噪估计
        let (_, _, ep) = run(&[(200, true), (200, false)]);
        assert_eq!(ep.threshold(), SPEECH_RMS);
    }

    #[test]
    fn onset_and_trim_point() {
        let (_, _, ep) = run(&[(1_000, false), (2_000, true), (2_000, false)]);
        assert_eq!(ep.onset_secs(), Some(1.0));
        assert_eq!(trim_start_sample(1.0), 14_400, "开口前留 100 ms");
        assert_eq!(trim_start_sample(0.05), 0, "不早于开头");
        let (_, _, ep) = run(&[(6_000, false)]);
        assert_eq!(ep.onset_secs(), None);
    }

    /// 两句提示叠着念：先开始、后念完的那句不能把新一代的请求顶掉。
    #[test]
    fn an_older_prompt_finishing_late_does_not_replace_a_newer_request() {
        let _g = test_guard();
        let old = ticket();
        let new = ticket();
        assert!(post(new, Purpose::Enroll { gen: 2, retries: 0 }));
        assert!(!post(old, Purpose::Enroll { gen: 1, retries: 0 }), "旧的不覆盖");
        assert_eq!(pending(), Some(Purpose::Enroll { gen: 2, retries: 0 }));
        assert!(post(ticket(), PASS), "更新的照常覆盖");
        assert_eq!(pending(), Some(PASS));
        cancel();
    }

    #[test]
    fn ordinals() {
        assert_eq!(ordinal_zh(1), "一");
        assert_eq!(ordinal_zh(3), "三");
        assert_eq!(ordinal_zh(12), "12");
    }
}
