//! 方言改写专用的 Ornith 9B 边车：选了方言才拉起，切回非方言就收掉（jason 2026-12-18 拍板）。
//!
//! ## 为什么单开一个边车
//!
//! 方言改写（`crate::dialect`）要 9B 才改得像样（2B 对话模型几乎原样退回普通话，
//! Qwen3-4B 改得浅、Qwen2.5-3B 出乱码，均为 2026-12-18 实测）。原来借用理解层的
//! 8793，两个问题：① 没人拉起它，方言静默退回普通话；② 8793 一开，输入法那条线的
//! 纠错 + 标签也会用它，每轮输入多约 4.6 s。所以这里用**独立端口**（默认 8798，
//! `dialect_llm_url` 可改）、独立进程，输入法完全不受影响。
//!
//! ## 生命周期（判据只有一个：**当前全局 `tts_style` 是不是中文方言 / 台湾腔**）
//!
//! - 配置变了（菜单、语音指令、启动）→ 后台 [`reconcile_async`]，串行、合并；每跑完一次
//!   再读一遍配置，变了就再跑一次（停止请求不会被合并吞掉）。
//! - 要：能用就用（就绪 = 一次 1 token 的真实补全成功，不是 `/health` 200）；模型没校验过
//!   就后台校验 / 下载（钉 revision + 逐文件 sha256，校验过写标记文件）；在就用
//!   `mlx_lm.server` 拉起（与对话 LLM 同一个 venv），等就绪最多 [`READY_TIMEOUT`]。
//! - 不要：停掉下载（`.part` 保留续传）、收掉**我们的**进程（拉起的、或上次没收干净后接回的）。
//! - 15 分钟没有改写请求 → 收掉（[`IDLE_LIMIT`]）；下一次要改写时再拉起（那几句先按普通话念）。
//! - 菜单退出：`talk::shutdown_spawned` → [`on_shutdown`]；信号：子进程 pid 在 `talk` 的信号槽位里；
//!   强杀留下的孤儿靠 pid 文件（`<数据目录>/run/dialect-llm.pid`），下次对齐时核对命令行后接回或收掉。
//!
//! 宿主单条 speak 指定了方言、而全局是普通话时**不拉起**，这一条按原文念（不为一条播报起 8 GB 的进程）。
//!
//! ## 诚实边界
//!
//! 只在选了方言时才占内存（实测 RSS 约 5.3 GB，按 8 GB 预留）。改写出来的方言地不地道
//! 没有自动判据，只能人耳验收。真实拉起 / 下载 / 空闲回收没有在测试里跑（测试不起模型、不联网）。

use crate::download::{self, Fail};
use crate::i18n::Lang;
use crate::sidecar::Transport;
use crate::talk::{self, EndpointHealth};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 默认端口与地址。**不是** 8793（理解层）也不是 8794（对话 LLM）。
pub const DEFAULT_PORT: u16 = 8798;
pub const DEFAULT_URL: &str = "http://127.0.0.1:8798";

/// 多久没有改写请求就收掉边车。
pub const IDLE_LIMIT: Duration = Duration::from_secs(15 * 60);

/// 拉起后等就绪的上限（9B 权重约 8 GB，冷加载要十几秒到几十秒）。
pub const READY_TIMEOUT: Duration = Duration::from_secs(120);

/// 就绪探测：一次 1 token 补全的超时。
const PROBE_TIMEOUT_SECS: u64 = 10;

/// 一次拉起失败后，改写路径上隔多久才再自动重试（菜单切换不受限）。
const RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// 校验标记文件名（内容 = 钉死的 revision）。有它且文件齐全 = 这份模型校验过。
pub const VERIFIED_MARKER: &str = ".agentear-verified";

/// 与 `scripts/setup-llm.sh` 同一个仓库、同一个钉死的 revision。
pub const HF_REPO: &str = "mlx-community/Ornith-1.0-9B-6bit";
pub const HF_REV: &str = "a2800933352a607ffbb1f814295fc3ff8e10ad69";

/// 一个模型文件：名字、sha256、字节数。
#[derive(Debug, Clone, Copy)]
pub struct ModelFile {
    pub name: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// `setup-llm.sh` 里 `hf_get` 的全部文件（必需 + 可选；这个 revision 上全都存在）。
/// sha256 = `scripts/pins/ornith-1.0-9b-6bit.sha256`；字节数取自 HF API tree（2026-12-18）。
/// 测试钉住与清单一致。
pub const FILES: &[ModelFile] = &[
    ModelFile { name: "config.json", sha256: "eb213353fa0e0f6da8f926399c67669318f3068790836be41037609062a903a2", bytes: 3876 },
    ModelFile { name: "model.safetensors.index.json", sha256: "4d886df8279a76107c8f6b1bc03d30ac6561bd548be640c39e3718454890256d", bytes: 123592 },
    ModelFile { name: "tokenizer.json", sha256: "06b9509352d2af50381ab2247e083b80d32d5c0aba91c272ca9ff729b6a0e523", bytes: 19989325 },
    ModelFile { name: "tokenizer_config.json", sha256: "c908cd42c5e6eac721445fb70841e45845a6a269c6ef2c595e97a578a9724671", bytes: 1168 },
    ModelFile { name: "generation_config.json", sha256: "be19d3c48cd249efd6e0327b69916caae8279007dd14c0aad86f7b6b28c5d148", bytes: 137 },
    ModelFile { name: "chat_template.jinja", sha256: "8b4d21a1e70ccbc8849e5e5e6dd32f3acfb2e2060739475909edc6e9b27c7165", bytes: 7594 },
    ModelFile { name: "vocab.json", sha256: "ce99b4cb2983d118806ce0a8b777a35b093e2000a503ebde25853284c9dfa003", bytes: 6722759 },
    ModelFile { name: "preprocessor_config.json", sha256: "27225450ac9c6529872ee1924fcb0962ff5634834f817040f444118116f4e516", bytes: 390 },
    ModelFile { name: "processor_config.json", sha256: "45fc17c8dd2474af6b493b52483c26c0584b0082d368c480f9fa611e73070040", bytes: 991 },
    ModelFile { name: "video_preprocessor_config.json", sha256: "7768af27c1fafa9cc9011c1dc20067e03f8915e03b63504550e11d5066986d13", bytes: 385 },
    ModelFile { name: "model-00001-of-00002.safetensors", sha256: "687a45da3d6bfa2aa1a7151d8cfe242cdee24305756ea9a57a58b78b0c82d9a9", bytes: 5348886415 },
    ModelFile { name: "model-00002-of-00002.safetensors", sha256: "89fecf123a9956f8a9fc6215343ba85f691e3a90eb32f667b3ac8c0e85c34a82", bytes: 2839518494 },
];

/// 全部文件的总字节数（约 8.2 GB）。
pub fn total_bytes(files: &[ModelFile]) -> u64 {
    files.iter().map(|f| f.bytes).sum()
}

// ---------------------------------------------------------------- 纯函数

/// 这个 `tts_style` 要不要方言边车：与「要不要改写正文」同一个判据。
pub fn wants_sidecar(style: &str) -> bool {
    crate::dialect::target_for_style(style).is_some()
}

fn wants_now() -> bool {
    wants_sidecar(&crate::config::get().tts_style)
}

/// 解析后的端点：`base` 是探测 / 请求用的地址（本机一律规范成 127.0.0.1），
/// `spawn_port` 只有本机地址才有（我们只在本机拉起）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub base: String,
    pub spawn_port: Option<u16>,
}

/// 纯函数：配置的地址 → 端点。
///
/// - 只有 `http://127.0.0.1` / `http://localhost` 才拉起，探测和请求都走 `127.0.0.1`
///   （`localhost` 可能先解析成 `::1`，而我们只在 127.0.0.1 上听）；没写端口 = 8798（不是 80）。
/// - `[::1]`、带 `user@`、https、别的主机：只连不拉，地址原样用。
pub fn parse_endpoint(raw: Option<&str>) -> Endpoint {
    let raw = raw.map(str::trim).filter(|u| !u.is_empty()).unwrap_or(DEFAULT_URL);
    let raw = raw.trim_end_matches('/');
    let remote = || Endpoint { base: raw.to_string(), spawn_port: None };
    let Some(rest) = raw.strip_prefix("http://") else {
        return remote();
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.contains('@') || authority.starts_with('[') {
        return remote();
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(p) if p > 0 => (h, p),
            _ => return remote(),
        },
        None => (authority, DEFAULT_PORT),
    };
    if !matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost") {
        return remote();
    }
    Endpoint { base: format!("http://127.0.0.1:{port}{path}"), spawn_port: Some(port) }
}

/// 当前配置的端点。
pub fn endpoint(cfg: &crate::config::Config) -> Endpoint {
    parse_endpoint(cfg.dialect_llm_url.as_deref())
}

/// `mlx_lm.server` 以模型路径当模型 id：请求体里的 `model` 必须是同一个字符串，
/// 否则它会去按这个名字另找（下载）一个模型。
pub fn model_id(model_dir: &Path) -> String {
    model_dir.to_string_lossy().into_owned()
}

/// 拉起命令。`enable_thinking: false` 不能省：不加时 `content` 是空的（只有推理段）。
pub fn server_command(server_bin: &Path, model_dir: &Path, port: u16) -> Vec<String> {
    vec![
        server_bin.to_string_lossy().into_owned(),
        "--model".into(),
        model_id(model_dir),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "--chat-template-args".into(),
        r#"{"enable_thinking": false}"#.into(),
    ]
}

/// 纯函数：`ps -o command=` 读到的命令行是不是**我们这条**（mlx_lm.server + 这个模型目录 + 这个端口）。
/// pid 会被系统复用，发信号前必须核对；宁可漏收，不能误杀。
pub fn cmdline_matches(cmd: &str, model_dir: &Path, port: u16) -> bool {
    let has_arg = |flag: &str, val: &str| {
        let pat = format!("{flag} {val}");
        cmd.match_indices(&pat)
            .any(|(i, _)| cmd[i + pat.len()..].chars().next().is_none_or(|c| c == ' '))
    };
    cmd.contains("mlx_lm.server") && has_arg("--model", &model_id(model_dir)) && has_arg("--port", &port.to_string())
}

/// pid 文件内容：`<pid>\n<port>\n<模型目录>`。
pub fn format_pid_file(pid: i32, port: u16, dir: &Path) -> String {
    format!("{pid}\n{port}\n{}\n", dir.display())
}

pub fn parse_pid_file(s: &str) -> Option<(i32, u16, PathBuf)> {
    let mut it = s.lines();
    let pid: i32 = it.next()?.trim().parse().ok().filter(|p| *p > 0)?;
    let port: u16 = it.next()?.trim().parse().ok()?;
    let dir = it.next().map(str::trim).filter(|d| !d.is_empty())?;
    Some((pid, port, PathBuf::from(dir)))
}

/// 一个文件在某个端点上的下载地址（钉 revision）。
pub fn hf_url(endpoint: &str, file: &str) -> String {
    format!("{}/{HF_REPO}/resolve/{HF_REV}/{file}", endpoint.trim_end_matches('/'))
}

/// 下载端点：环境里的 `HF_ENDPOINT`（镜像）优先、官方站兜底（同 `setup-llm.sh`）。
/// 内容都过 sha256，镜像给错内容会被挡下。
pub fn endpoints(hf_endpoint: Option<&str>) -> Vec<String> {
    let official = "https://huggingface.co".to_string();
    let mut out = Vec::new();
    if let Some(e) = hf_endpoint.map(|e| e.trim().trim_end_matches('/')).filter(|e| !e.is_empty()) {
        out.push(e.to_string());
    }
    if !out.contains(&official) {
        out.push(official);
    }
    out
}

/// 这个文件是不是「普通文件、字节数对」（**不跟随符号链接**：链接一律不算）。
fn file_ok(dir: &Path, f: &ModelFile) -> bool {
    fs::symlink_metadata(dir.join(f.name)).is_ok_and(|m| m.is_file() && m.len() == f.bytes)
}

/// 目录里还缺哪些文件（不存在、是链接 / 目录、或字节数不对）。
pub fn missing_files<'a>(dir: &Path, files: &'a [ModelFile]) -> Vec<&'a ModelFile> {
    files.iter().filter(|f| !file_ok(dir, f)).collect()
}

/// 这份模型能不能直接用：文件齐全（字节数对、不是链接）**且**有我们写的校验标记（内容 = 钉死的 revision）。
/// 标记只在逐文件 sha256 全部通过后写；之后启动只看字节数，不重算 8 GB 的 sha。
pub fn verified_complete(dir: &Path, files: &[ModelFile]) -> bool {
    let marker_ok = fs::symlink_metadata(dir.join(VERIFIED_MARKER)).is_ok_and(|m| m.is_file())
        && fs::read_to_string(dir.join(VERIFIED_MARKER)).is_ok_and(|s| s.trim() == HF_REV);
    marker_ok && missing_files(dir, files).is_empty()
}

/// 纯函数：用哪个模型目录。优先数据目录下那份；那份不齐、而 `~/.agentear` 下（`setup-llm.sh`
/// 的默认位置）齐全时用后者——不为换了数据目录再下 8 GB。
pub fn choose_model_dir(primary: &Path, fallback: Option<&Path>, files: &[ModelFile]) -> PathBuf {
    if verified_complete(primary, files) {
        return primary.to_path_buf();
    }
    match fallback {
        Some(fb) if fb != primary && missing_files(fb, files).is_empty() => fb.to_path_buf(),
        _ => primary.to_path_buf(),
    }
}

/// 探测结果（就绪 = 真实补全成功）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// 1 token 补全成功。
    Ready,
    /// 连接被拒：没人在听。
    Down,
    /// 有东西在听，但补全不成功（还在加载、加载器崩了、或不是我们的服务）。
    Busy,
}

/// 后台对齐时要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 不要方言：收掉我们的。
    Stop,
    /// 已经能用（我们的或用户自己起的），直接用。
    UseExisting,
    /// 远端地址用不了：我们不拉别人的服务。
    Unreachable,
    /// 我们的进程在、但不应答：收掉重拉。
    RestartOurs,
    /// 端口上有别的东西在听（不是我们的）：不拉起。
    PortBusy,
    /// venv 里没有 `mlx_lm.server`（先于下载判断：没它下了 8 GB 也用不上）。
    MissingServer,
    /// 模型没校验过 / 不全：后台校验、下载。
    Prepare,
    /// 拉起。
    Spawn(u16),
}

/// 纯函数：要不要 / 现在什么状况 → 做什么。
pub fn decide(
    want: bool,
    probe: Probe,
    spawn_port: Option<u16>,
    ours_alive: bool,
    server_present: bool,
    model_ready: bool,
) -> Action {
    if !want {
        return Action::Stop;
    }
    if probe == Probe::Ready {
        return Action::UseExisting;
    }
    let Some(port) = spawn_port else {
        return Action::Unreachable;
    };
    if ours_alive {
        return Action::RestartOurs;
    }
    if probe == Probe::Busy {
        return Action::PortBusy;
    }
    if !server_present {
        return Action::MissingServer;
    }
    if !model_ready {
        return Action::Prepare;
    }
    Action::Spawn(port)
}

/// 空闲回收判据：没有请求在飞、且最后一次使用距今超过上限。
pub fn idle_reap_due(inflight: u32, idle: Option<Duration>, limit: Duration) -> bool {
    inflight == 0 && idle.is_some_and(|d| d >= limit)
}

/// 纯函数：1 token 补全的请求体。
pub fn probe_body(model_id: &str) -> String {
    serde_json::json!({
        "model": model_id,
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1,
        "temperature": 0,
    })
    .to_string()
}

/// 纯函数：补全响应算不算「模型能用」——有非空的 `choices`。
pub fn completion_ok(raw: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("choices").and_then(|c| c.as_array()).map(|a| !a.is_empty()))
        .unwrap_or(false)
}

// ---------------------------------------------------------------- 状态（给菜单看）

/// 不可用的原因（菜单里按界面语言显示；细节写日志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    NoServer,
    PortBusy(u16),
    Unreachable,
    Download,
    Disk,
    StartFailed,
    /// 进程自己退出了。
    Exited,
    NoDataDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 没选方言（或还没对齐过）。
    Off,
    Verifying { done: u64, total: u64 },
    Downloading { done: u64, total: u64 },
    Starting,
    Ready,
    /// 空闲超时收掉了，下次要改写时再拉起。
    Idle,
    Failed(FailKind),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Off);

fn set_status(s: Status) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

/// 当前状态：校验 / 下载在进行时报进度，否则报最近一次对齐的结果。
pub fn status() -> Status {
    if let Some(j) = job_snapshot() {
        return if j.verifying {
            Status::Verifying { done: j.done, total: j.total }
        } else {
            Status::Downloading { done: j.done, total: j.total }
        };
    }
    *STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

fn gb(b: u64) -> String {
    format!("{:.1}", b as f64 / 1e9)
}

/// 菜单「方言」下面那一行。
pub fn status_text(lang: Lang, s: &Status) -> String {
    let p = |en: &str, zh: &str, th: &str| match lang {
        Lang::En => en.to_string(),
        Lang::Zh => zh.to_string(),
        Lang::Th => th.to_string(),
    };
    match *s {
        Status::Off => p(
            "Dialect model (Ornith 9B): not started — reads as Mandarin",
            "方言模型（Ornith 9B）：未启动，先按普通话念",
            "โมเดลภาษาถิ่น (Ornith 9B): ยังไม่เริ่ม อ่านเป็นจีนกลางไปก่อน",
        ),
        Status::Verifying { done, total } => {
            let (d, t) = (gb(done), gb(total));
            p(
                &format!("Verifying dialect model {d}/{t} GB — reads as Mandarin meanwhile"),
                &format!("校验方言模型 {d}/{t} GB，完成前按普通话念"),
                &format!("กำลังตรวจสอบโมเดลภาษาถิ่น {d}/{t} GB ระหว่างนี้อ่านเป็นจีนกลาง"),
            )
        }
        Status::Downloading { done, total } => {
            let (d, t) = (gb(done), gb(total));
            p(
                &format!("Downloading dialect model {d}/{t} GB — reads as Mandarin meanwhile"),
                &format!("方言模型下载中 {d}/{t} GB，下完前按普通话念"),
                &format!("กำลังดาวน์โหลดโมเดลภาษาถิ่น {d}/{t} GB ระหว่างนี้อ่านเป็นจีนกลาง"),
            )
        }
        Status::Starting => p(
            "Dialect model starting (about 5–8 GB RAM) — reads as Mandarin meanwhile",
            "方言模型启动中（约占 5–8 GB 内存），就绪前按普通话念",
            "กำลังเริ่มโมเดลภาษาถิ่น (ใช้ RAM ราว 5–8 GB) ระหว่างนี้อ่านเป็นจีนกลาง",
        ),
        Status::Ready => p(
            "Dialect model ready (Ornith 9B, about 5–8 GB RAM; stops when you leave dialects)",
            "方言模型已就绪（Ornith 9B，约占 5–8 GB 内存；切回非方言即释放）",
            "โมเดลภาษาถิ่นพร้อม (Ornith 9B ใช้ RAM ราว 5–8 GB; ปิดเมื่อเลิกใช้ภาษาถิ่น)",
        ),
        Status::Idle => p(
            "Dialect model stopped after 15 min idle; restarts on next use",
            "方言模型空闲 15 分钟已停，下次说话时再启动",
            "โมเดลภาษาถิ่นหยุดหลังว่าง 15 นาที จะเริ่มใหม่เมื่อใช้ครั้งถัดไป",
        ),
        Status::Failed(k) => {
            let why = match k {
                FailKind::NoServer => p(
                    "mlx_lm missing — run scripts/setup-talk.sh",
                    "缺 mlx_lm，先跑 scripts/setup-talk.sh",
                    "ไม่มี mlx_lm ให้รัน scripts/setup-talk.sh",
                ),
                FailKind::PortBusy(port) => p(
                    &format!("port {port} is used by another program"),
                    &format!("端口 {port} 被别的程序占着"),
                    &format!("พอร์ต {port} ถูกโปรแกรมอื่นใช้อยู่"),
                ),
                FailKind::Unreachable => p("endpoint unreachable", "连不上配置的地址", "เชื่อมต่อปลายทางไม่ได้"),
                FailKind::Download => p("download failed", "下载失败", "ดาวน์โหลดล้มเหลว"),
                FailKind::Disk => p("not enough disk space", "磁盘空间不足", "พื้นที่ดิสก์ไม่พอ"),
                FailKind::StartFailed => p("failed to start", "启动失败", "เริ่มไม่สำเร็จ"),
                FailKind::Exited => p("process exited", "进程退出", "โปรเซสหยุดทำงาน"),
                FailKind::NoDataDir => p("no data directory", "找不到数据目录", "ไม่พบโฟลเดอร์ข้อมูล"),
            };
            p(
                &format!("Dialect model unavailable: {why} — reads as Mandarin"),
                &format!("方言模型不可用：{why}，按普通话念"),
                &format!("โมเดลภาษาถิ่นใช้ไม่ได้: {why} อ่านเป็นจีนกลาง"),
            )
        }
    }
}

// ---------------------------------------------------------------- 路径

/// 数据目录下的模型目录：`<数据目录>/llm/models/ornith`。
fn primary_model_dir() -> Option<PathBuf> {
    crate::data_root().ok().map(|d| d.join("llm").join("models").join("ornith"))
}

/// `setup-llm.sh` 的默认位置：`~/.agentear/llm/models/ornith`。
fn home_model_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".agentear").join("llm").join("models").join("ornith"))
}

/// 这次要用的模型目录（见 [`choose_model_dir`]）。
pub fn model_dir() -> Option<PathBuf> {
    let primary = primary_model_dir()?;
    Some(choose_model_dir(&primary, home_model_dir().as_deref(), FILES))
}

/// 改写请求里的模型名：最近一次对齐选定的目录；还没对齐过就按当前选择算。
pub fn active_model_id() -> Option<String> {
    if let Some(d) = ACTIVE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(model_id(&d));
    }
    model_dir().map(|d| model_id(&d))
}

/// 与对话 LLM 同一个 venv：`AGENTEAR_TALK_VENV`，默认 `~/.agentear/llm/venv`（同 `serve-talk-llm.sh`）。
pub fn venv_dir() -> Option<PathBuf> {
    match std::env::var("AGENTEAR_TALK_VENV") {
        Ok(v) if !v.trim().is_empty() => Some(PathBuf::from(v)),
        _ => dirs::home_dir().map(|h| h.join(".agentear").join("llm").join("venv")),
    }
}

pub fn server_bin(venv: &Path) -> PathBuf {
    venv.join("bin").join("mlx_lm.server")
}

fn pid_file() -> Option<PathBuf> {
    crate::data_root().ok().map(|d| d.join("run").join("dialect-llm.pid"))
}

// ---------------------------------------------------------------- 运行态

/// 对齐串行跑（菜单连点、改写路径反复触发都只排一个）。
static RUN: Mutex<()> = Mutex::new(());
/// 已经有一次对齐排着队、还没开始——再来的请求不用再排（开始时读的是最新配置）。
static QUEUED: AtomicBool = AtomicBool::new(false);
static LAST_FAIL: Mutex<Option<Instant>> = Mutex::new(None);
static REAPER_STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 我们的进程。`adopted` = 上次没收干净、这次核对命令行后接回来的（不是我们的子进程，
/// 不在 `talk` 的登记表 / 信号槽位里，收它要先重核命令行）。
#[derive(Debug, Clone)]
struct Ours {
    pid: i32,
    adopted: bool,
    port: u16,
    dir: PathBuf,
}

static OURS: Mutex<Option<Ours>> = Mutex::new(None);

fn ours() -> Option<Ours> {
    OURS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

struct UseState {
    last: Option<Instant>,
    inflight: u32,
}

static USE: Mutex<UseState> = Mutex::new(UseState { last: None, inflight: 0 });

/// 一次改写请求：进入时占住「正在用」，离开时记下时间（空闲从请求结束起算）。
pub struct InUse;

impl InUse {
    pub fn enter() -> Self {
        let mut u = USE.lock().unwrap_or_else(|e| e.into_inner());
        u.inflight = u.inflight.saturating_add(1);
        u.last = Some(Instant::now());
        Self
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let mut u = USE.lock().unwrap_or_else(|e| e.into_inner());
        u.inflight = u.inflight.saturating_sub(1);
        u.last = Some(Instant::now());
    }
}

fn mark_used() {
    USE.lock().unwrap_or_else(|e| e.into_inner()).last = Some(Instant::now());
}

/// `/health` 结果缓存（改写路径每句都问，3 s 内复用）。收进程时作废。
static HEALTH_CACHE: Mutex<Option<(String, Instant, bool)>> = Mutex::new(None);

fn invalidate_cache() {
    *HEALTH_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn health_up_cached(url: &str) -> bool {
    let mut c = HEALTH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((u, at, ok)) = c.as_ref() {
        if u == url && at.elapsed() < Duration::from_secs(3) {
            return *ok;
        }
    }
    let ok = talk::probe_health(url).0 == EndpointHealth::Up;
    *c = Some((url.to_string(), Instant::now(), ok));
    ok
}

/// 改写前的判断：最近一次对齐确认过「真能补全」（状态 Ready），且端口还在应答（`/health`，缓存 3 s）。
pub fn ready_for_rewrite(url: &str) -> bool {
    status() == Status::Ready && health_up_cached(url)
}

/// 真实就绪探测：没人听 → Down；1 token 补全成功 → Ready；其余 → Busy。
fn probe(url: &str, model: &str) -> Probe {
    if talk::probe_health(url).0 == EndpointHealth::Down {
        return Probe::Down;
    }
    match crate::sidecar::Curl.post_json(url, &probe_body(model), PROBE_TIMEOUT_SECS) {
        Ok(raw) if completion_ok(&raw) => Probe::Ready,
        _ => Probe::Busy,
    }
}

/// 配置变了（菜单 / 语音指令 / 启动）：后台按当前 `tts_style` 拉起或收掉。
pub fn reconcile_async() {
    // 测试里绝不拉起模型、不下载（语音指令 / 菜单接线的测试会走到这里）。
    if cfg!(test) || cfg!(feature = "app-store") {
        return;
    }
    if QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("dialect-llm".into()).spawn(|| {
        let _run = RUN.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            QUEUED.store(false, Ordering::SeqCst);
            let want = wants_now();
            reconcile(want);
            // 跑的这段时间里配置变了：再跑一次（停止请求不会被合并吞掉）。
            if wants_now() == want {
                break;
            }
        }
    });
    if let Err(e) = spawned {
        QUEUED.store(false, Ordering::SeqCst);
        log::error!("起方言边车线程失败：{e}");
    }
}

/// 改写路径发现边车没就绪：全局仍选着方言时请后台对齐（空闲回收之后的「下次要用」走这里）。
/// 失败后 [`RETRY_BACKOFF`] 内、或校验 / 下载进行中，不重复请求。
pub fn on_rewrite_unavailable() {
    if !wants_now() || job_snapshot().is_some() {
        return;
    }
    let recent_fail = LAST_FAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|t| t.elapsed() < RETRY_BACKOFF);
    if !recent_fail {
        reconcile_async();
    }
}

fn fail(kind: FailKind, detail: &str) {
    log::warn!("方言改写模型不可用（{detail}）——方言先按普通话念");
    *LAST_FAIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    set_status(Status::Failed(kind));
}

fn cmdline_of(pid: i32) -> Option<String> {
    std::process::Command::new("/bin/ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn process_matches(pid: i32, dir: &Path, port: u16) -> bool {
    cmdline_of(pid).is_some_and(|c| cmdline_matches(&c, dir, port))
}

/// 收一个不是我们子进程的 pid（接回的 / 孤儿）：**每次发信号前都重核命令行**。
fn terminate_verified(pid: i32, dir: &Path, port: u16) -> bool {
    if !process_matches(pid, dir, port) {
        return false;
    }
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if !process_matches(pid, dir, port) {
            return true;
        }
    }
    if process_matches(pid, dir, port) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    true
}

fn write_pid_file(o: &Ours) {
    let Some(p) = pid_file() else { return };
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Err(e) = fs::write(&p, format_pid_file(o.pid, o.port, &o.dir)) {
        log::warn!("写 {} 失败（强退后可能留下孤儿进程）：{e}", p.display());
    }
}

fn remove_pid_file() {
    if let Some(p) = pid_file() {
        let _ = fs::remove_file(p);
    }
}

/// 我们的进程还在不在（子进程看登记表；接回的看命令行）。
fn ours_alive() -> bool {
    match ours() {
        None => false,
        Some(o) if o.adopted => process_matches(o.pid, &o.dir, o.port),
        Some(o) => talk::tracked_alive(o.pid),
    }
}

/// 收掉我们的进程（拉起的或接回的）。返回有没有真的收掉一个活进程。
fn stop_ours(why: &str) -> bool {
    let Some(o) = OURS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return false;
    };
    let stopped = if o.adopted { terminate_verified(o.pid, &o.dir, o.port) } else { talk::kill_child(o.pid) };
    remove_pid_file();
    invalidate_cache();
    if stopped {
        log::info!("{why}：关掉方言改写模型（pid {}）", o.pid);
    }
    stopped
}

/// 上次强退留下的那个：命令行对得上我们的 mlx_lm.server，就按需接回（要、且端口和目录都对）或收掉。
/// 对不上（pid 被复用 / 进程已不在）只删 pid 文件。
fn handle_orphan(want: bool, port: Option<u16>, dir: &Path) {
    if ours().is_some() {
        return;
    }
    let Some(p) = pid_file() else { return };
    let Some((pid, old_port, old_dir)) = fs::read_to_string(&p).ok().as_deref().and_then(parse_pid_file) else {
        let _ = fs::remove_file(&p);
        return;
    };
    if !process_matches(pid, &old_dir, old_port) {
        let _ = fs::remove_file(&p);
        return;
    }
    if want && port == Some(old_port) && old_dir == dir {
        log::info!("接回上次留下的方言改写模型（pid {pid}，端口 {old_port}）");
        *OURS.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Ours { pid, adopted: true, port: old_port, dir: old_dir });
    } else {
        log::warn!("收掉上次留下的方言改写模型（pid {pid}，端口 {old_port}）");
        terminate_verified(pid, &old_dir, old_port);
        let _ = fs::remove_file(&p);
    }
}

/// 菜单退出 / 重启 / 更新：收掉接回的那个、删 pid 文件、停下载。子进程由 `shutdown_spawned` 收。
pub fn on_shutdown() {
    cancel_job();
    let Some(o) = OURS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    if o.adopted {
        terminate_verified(o.pid, &o.dir, o.port);
    } else {
        talk::kill_child(o.pid);
    }
    remove_pid_file();
}

/// 后台对齐一次（握着 [`RUN`]）。`want` = 开始时全局 `tts_style` 是不是方言。
fn reconcile(want: bool) {
    let cfg = crate::config::get();
    let ep = endpoint(&cfg);
    let Some(dir) = model_dir() else {
        if !want {
            stop_ours("切回非方言");
            set_status(Status::Off);
            return;
        }
        return fail(FailKind::NoDataDir, "找不到数据目录");
    };
    handle_orphan(want, ep.spawn_port, &dir);
    if !want {
        cancel_job();
        stop_ours("切回非方言");
        set_status(Status::Off);
        return;
    }
    *ACTIVE_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    let id = model_id(&dir);
    let bin = venv_dir().map(|v| server_bin(&v));
    let server = bin.as_ref().is_some_and(|b| b.is_file());
    for attempt in 0..2 {
        let pr = probe(&ep.base, &id);
        let action = decide(true, pr, ep.spawn_port, ours_alive(), server, verified_complete(&dir, FILES));
        match action {
            Action::Stop => return,
            Action::UseExisting => {
                log::info!("方言改写模型可用（{}）", ep.base);
                set_status(Status::Ready);
                mark_used();
                if ours().is_some() {
                    start_reaper();
                }
                return;
            }
            Action::Unreachable => {
                return fail(FailKind::Unreachable, &format!("{} 用不了（{pr:?}）；远端地址只连不拉", ep.base))
            }
            Action::RestartOurs if attempt == 0 => {
                stop_ours("方言改写模型不应答，重拉");
                std::thread::sleep(Duration::from_secs(1));
            }
            Action::RestartOurs => return fail(FailKind::StartFailed, "收掉重拉后仍不应答"),
            Action::PortBusy => {
                return fail(
                    FailKind::PortBusy(ep.spawn_port.unwrap_or(0)),
                    &format!("{} 上有别的程序在听，补全不成功", ep.base),
                )
            }
            Action::MissingServer => {
                return fail(
                    FailKind::NoServer,
                    &format!(
                        "找不到 {}，先跑 scripts/setup-talk.sh（或用 AGENTEAR_TALK_VENV 指一个装了 mlx-lm 的 venv）",
                        bin.as_deref().map(|b| b.display().to_string()).unwrap_or_default()
                    ),
                )
            }
            Action::Prepare => {
                log::info!("方言改写要 Ornith 9B，{} 下的模型没校验过或不全——后台校验 / 下载", dir.display());
                return start_prepare(dir);
            }
            Action::Spawn(port) => {
                return spawn_and_wait(&ep.base, &dir, bin.as_deref().unwrap_or(Path::new("")), port)
            }
        }
    }
}

fn spawn_and_wait(url: &str, dir: &Path, bin: &Path, port: u16) {
    stop_ours("方言改写模型没有应答");
    set_status(Status::Starting);
    let cmd = server_command(bin, dir, port);
    log::info!("拉起方言改写模型（Ornith 9B，端口 {port}）：{}", cmd.join(" "));
    let pid = match talk::spawn_sidecar("方言 LLM", &cmd) {
        Ok(p) => p,
        Err(e) => return fail(FailKind::StartFailed, &format!("{e:#}")),
    };
    let o = Ours { pid, adopted: false, port, dir: dir.to_path_buf() };
    write_pid_file(&o);
    *OURS.lock().unwrap_or_else(|e| e.into_inner()) = Some(o);
    let id = model_id(dir);
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        // 等的时候切回了非方言：不再等，收掉。
        if !wants_now() {
            stop_ours("拉起期间已切回非方言");
            set_status(Status::Off);
            return;
        }
        // 先看进程还在不在，再信探测（端口上可能是别人）。
        if !talk::tracked_alive(pid) {
            OURS.lock().unwrap_or_else(|e| e.into_inner()).take();
            remove_pid_file();
            return fail(FailKind::Exited, &format!("mlx_lm.server（pid {pid}）启动后退出了"));
        }
        if probe(url, &id) == Probe::Ready {
            break;
        }
        if started.elapsed() >= READY_TIMEOUT {
            stop_ours("方言改写模型没起来");
            return fail(FailKind::StartFailed, &format!("mlx_lm.server 没在 {READY_TIMEOUT:?} 内完成一次补全"));
        }
    }
    log::info!("方言改写模型就绪（{:.1}s）", started.elapsed().as_secs_f32());
    // 就绪后再读一次配置：已经不要了就收掉。
    if !wants_now() {
        stop_ours("拉起期间已切回非方言");
        set_status(Status::Off);
        return;
    }
    set_status(Status::Ready);
    invalidate_cache();
    mark_used();
    start_reaper();
}

fn start_reaper() {
    if REAPER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("dialect-llm-idle".into()).spawn(|| loop {
        std::thread::sleep(Duration::from_secs(30));
        reap_idle(IDLE_LIMIT);
    });
    if spawned.is_err() {
        REAPER_STARTED.store(false, Ordering::SeqCst);
    }
}

fn reap_idle(limit: Duration) {
    // 正在对齐（拉起 / 收掉）时这一轮不动。
    let Ok(_run) = RUN.try_lock() else {
        return;
    };
    let Some(o) = ours() else { return };
    if !ours_alive() {
        OURS.lock().unwrap_or_else(|e| e.into_inner()).take();
        remove_pid_file();
        invalidate_cache();
        log::warn!("方言改写模型（pid {}）自己退出了，下次要用时再拉起", o.pid);
        set_status(Status::Failed(FailKind::Exited));
        return;
    }
    // 判定和收掉都握着 USE：新的改写请求会等这里做完，不会「刚探活成功就被杀」。
    let u = USE.lock().unwrap_or_else(|e| e.into_inner());
    if idle_reap_due(u.inflight, u.last.map(|t| t.elapsed()), limit) {
        let mins = limit.as_secs() / 60;
        if stop_ours(&format!("方言改写模型空闲 {mins} 分钟")) {
            set_status(Status::Idle);
        } else {
            // 没收到活进程：它已经不在了。
            set_status(Status::Failed(FailKind::Exited));
        }
    }
}

// ---------------------------------------------------------------- 校验 / 下载

#[derive(Clone)]
struct Job {
    verifying: bool,
    done: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

fn job_snapshot() -> Option<Job> {
    JOB.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 停掉正在进行的校验 / 下载（≤400 ms 内掐掉 curl，`.part` 保留续传）。
fn cancel_job() {
    if let Some(j) = JOB.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if !j.cancel.swap(true, Ordering::SeqCst) {
            log::info!("切回非方言：停掉方言模型的校验 / 下载（已下的部分保留，下次续传）");
        }
    }
}

/// 后台校验 / 下载模型（同时只一个）。完成后再对齐一次（仍选着方言就拉起）。
fn start_prepare(dir: PathBuf) {
    if cfg!(test) || cfg!(feature = "app-store") {
        return;
    }
    let cancel = {
        let mut job = JOB.lock().unwrap_or_else(|e| e.into_inner());
        if job.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        *job = Some(Job { verifying: true, done: 0, total: total_bytes(FILES), cancel: cancel.clone() });
        cancel
    };
    let spawned = std::thread::Builder::new().name("dialect-llm-download".into()).spawn(move || {
        let eps = endpoints(std::env::var("HF_ENDPOINT").ok().as_deref());
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            install_at(
                &dir,
                FILES,
                &|f| eps.iter().map(|e| hf_url(e, f)).collect(),
                &|verifying, done, total| {
                    if let Some(j) = JOB.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        j.verifying = verifying;
                        j.done = done;
                        j.total = total;
                    }
                },
                &cancel,
            )
        }))
        .unwrap_or_else(|_| Err(anyhow::Error::new(Fail::Io).context("下载线程 panic")));
        *JOB.lock().unwrap_or_else(|e| e.into_inner()) = None;
        match r {
            Ok(()) => {
                log::info!("方言改写模型（Ornith 9B）校验 / 下载完成：{}", dir.display());
                set_status(Status::Off);
                reconcile_async();
            }
            Err(e) if e.downcast_ref::<Fail>() == Some(&Fail::Cancelled) => {
                set_status(Status::Off);
                log::info!("方言模型校验 / 下载已停（{e:#}）");
            }
            Err(e) => {
                let kind = match e.downcast_ref::<Fail>() {
                    Some(Fail::Disk) => FailKind::Disk,
                    _ => FailKind::Download,
                };
                fail(kind, &format!("模型校验 / 下载失败：{e:#}（已下的部分保留，下次续传）"));
            }
        }
    });
    if let Err(e) = spawned {
        *JOB.lock().unwrap_or_else(|e| e.into_inner()) = None;
        log::error!("起方言模型下载线程失败：{e}");
    }
}

fn part_len(p: &Path) -> u64 {
    fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0)
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::SeqCst) {
        return Err(anyhow::Error::new(Fail::Cancelled).context("已取消"));
    }
    Ok(())
}

fn io_err(msg: String) -> anyhow::Error {
    anyhow::Error::new(Fail::Io).context(msg)
}

/// 算一个文件的 sha256，可取消。
fn sha256_of(p: &Path, cancel: &AtomicBool, on_bytes: &dyn Fn(u64)) -> Result<String> {
    let mut f = fs::File::open(p).map_err(|e| io_err(format!("打开 {} 失败: {e}", p.display())))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n_total = 0u64;
    loop {
        cancelled(cancel)?;
        let n = f.read(&mut buf).map_err(|e| io_err(format!("读 {} 失败: {e}", p.display())))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        n_total += n as u64;
        on_bytes(n_total);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// 把模型目录弄成「校验过」：
/// 1. 已经校验过（标记 + 文件齐全）→ 直接返回；
/// 2. 已有的文件：链接 / 目录删掉；字节数对的逐个算 sha256，不符删掉；
/// 3. 缺的下载：`.part` → sha256 + 字节数 → `sync_all` → 改名落地；
/// 4. 全部通过后写标记（先写临时文件再改名）。
///
/// 参数化，测试用 `file://`。`on_progress(是否在校验, 已完成字节, 总字节)`。
pub(crate) fn install_at(
    dir: &Path,
    files: &[ModelFile],
    urls_for: &dyn Fn(&str) -> Vec<String>,
    on_progress: &dyn Fn(bool, u64, u64),
    cancel: &AtomicBool,
) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| io_err(format!("建 {} 失败: {e}", dir.display())))?;
    // 跨进程互斥（两个 AgentEar 进程）。
    let _lock = download::FileLock::acquire(&dir.with_extension("lock"))?;
    if verified_complete(dir, files) {
        return Ok(());
    }
    let total = total_bytes(files);

    // ② 校验已有文件。
    let mut base = 0u64;
    on_progress(true, 0, total);
    for f in files {
        let p = dir.join(f.name);
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        if !m.is_file() {
            log::warn!("模型文件 {} 是链接 / 目录，拒用，删掉重下", f.name);
            fs::remove_file(&p)
                .or_else(|_| fs::remove_dir_all(&p))
                .map_err(|e| io_err(format!("清理 {} 失败: {e}", p.display())))?;
            continue;
        }
        if m.len() != f.bytes {
            continue; // 下面下载后改名覆盖
        }
        let got = sha256_of(&p, cancel, &|n| on_progress(true, base + n, total))?;
        if got != f.sha256 {
            log::warn!("模型文件 {} 的 sha256 与钉死的清单不符，删掉重下", f.name);
            fs::remove_file(&p).map_err(|e| io_err(format!("删 {} 失败: {e}", p.display())))?;
        } else {
            base += f.bytes;
        }
    }

    // ③ 下载缺的。
    let missing = missing_files(dir, files);
    let need: u64 = missing
        .iter()
        .map(|f| f.bytes.saturating_sub(part_len(&dir.join(format!("{}.part", f.name)))))
        .sum();
    if need > 0 {
        download::ensure_space(dir, need)?;
    }
    on_progress(false, base, total);
    for f in missing {
        cancelled(cancel)?;
        let part = dir.join(format!("{}.part", f.name));
        // `.part` 是链接 / 目录（curl 会顺着写到别处）、硬链接、或比目标还大（续传永远被拒）：先删。
        if let Ok(m) = fs::symlink_metadata(&part) {
            use std::os::unix::fs::MetadataExt;
            if !m.is_file() || m.nlink() > 1 || m.len() > f.bytes {
                fs::remove_file(&part)
                    .or_else(|_| fs::remove_dir_all(&part))
                    .map_err(|e| io_err(format!("清理 {} 失败: {e}", part.display())))?;
            }
        }
        if part_len(&part) < f.bytes {
            log::info!("下载 {}（{:.1} MB）", f.name, f.bytes as f64 / 1e6);
            let mut last = None;
            for u in urls_for(f.name) {
                match download::fetch_url(&u, f.bytes, &part, &|len| on_progress(false, base + len, total), Some(cancel)) {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) if e.downcast_ref::<Fail>() == Some(&Fail::Cancelled) => return Err(e),
                    Err(e) => {
                        log::warn!("{} 从 {u} 下载失败：{e:#}", f.name);
                        last = Some(e);
                    }
                }
            }
            if let Some(e) = last {
                return Err(e);
            }
        }
        download::verify_file(&part, f.sha256, f.bytes).with_context(|| format!("{} 校验失败（已删除）", f.name))?;
        fs::File::open(&part)
            .and_then(|fh| fh.sync_all())
            .map_err(|e| io_err(format!("落盘 {} 失败: {e}", part.display())))?;
        fs::rename(&part, dir.join(f.name)).map_err(|e| io_err(format!("落地 {} 失败: {e}", f.name)))?;
        base += f.bytes;
        on_progress(false, base, total);
    }

    // ④ 写标记。
    if !missing_files(dir, files).is_empty() {
        return Err(io_err("下载完仍缺文件".into()));
    }
    let tmp = dir.join(format!("{VERIFIED_MARKER}.tmp"));
    fs::write(&tmp, format!("{HF_REV}\n"))
        .and_then(|_| fs::File::open(&tmp)?.sync_all())
        .and_then(|_| fs::rename(&tmp, dir.join(VERIFIED_MARKER)))
        .map_err(|e| io_err(format!("写校验标记失败: {e}")))?;
    download::sync_dir(dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agentear-dialect-llm-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha(b: &[u8]) -> &'static str {
        Box::leak(format!("{:x}", Sha256::digest(b)).into_boxed_str())
    }

    fn mf(name: &'static str, content: &[u8]) -> ModelFile {
        ModelFile { name, sha256: sha(content), bytes: content.len() as u64 }
    }

    #[test]
    fn only_chinese_dialects_and_taiwan_want_the_sidecar() {
        for k in ["yue", "henan", "sichuan", "shandong", "dongbei", "tianjin", "minnan", "taiwan"] {
            assert!(wants_sidecar(k), "{k}");
        }
        for k in ["zh", "en", "en-gb", "en-us", "en-ca", "th", ""] {
            assert!(!wants_sidecar(k), "{k}");
        }
    }

    #[test]
    fn decide_covers_every_branch() {
        use Action::*;
        use Probe::*;
        let p = Some(8798);
        // 不要方言：一律收。
        assert_eq!(decide(false, Ready, p, true, true, true), Stop);
        // 真能补全就用（不管是谁起的、模型在不在本机）。
        assert_eq!(decide(true, Ready, None, false, false, false), UseExisting);
        // 远端地址用不了：不拉。
        assert_eq!(decide(true, Down, None, false, true, true), Unreachable);
        assert_eq!(decide(true, Busy, None, true, true, true), Unreachable);
        // 我们的进程在但不应答：收掉重拉，不报端口被占。
        assert_eq!(decide(true, Busy, p, true, true, true), RestartOurs);
        assert_eq!(decide(true, Down, p, true, true, true), RestartOurs);
        // 端口上是别人：不拉，也不下载。
        assert_eq!(decide(true, Busy, p, false, true, false), PortBusy);
        // 没人在听：先 venv（没它下了也白下）、再模型、最后拉起。
        assert_eq!(decide(true, Down, p, false, false, false), MissingServer);
        assert_eq!(decide(true, Down, p, false, true, false), Prepare);
        assert_eq!(decide(true, Down, p, false, true, true), Spawn(8798));
    }

    #[test]
    fn endpoint_normalizes_local_and_never_spawns_for_remote() {
        let e = |u: Option<&str>| parse_endpoint(u);
        let local = |port: u16| Endpoint { base: format!("http://127.0.0.1:{port}"), spawn_port: Some(port) };
        assert_eq!(e(None), local(8798));
        assert_eq!(e(Some("  ")), local(8798));
        assert_eq!(e(Some("http://127.0.0.1:9000/")), local(9000));
        assert_eq!(e(Some("http://localhost:9001")), local(9001), "localhost 规范成 127.0.0.1");
        assert_eq!(e(Some("http://LocalHost")), local(8798), "没写端口 = 8798，不是 80");
        assert_eq!(e(Some("http://127.0.0.1")), local(8798));
        for remote in [
            "http://[::1]:9002",
            "http://u:p@127.0.0.1:8798",
            "https://127.0.0.1:8798",
            "http://192.168.1.5:8798",
            "http://127.0.0.1:notaport",
            "nonsense",
        ] {
            let ep = e(Some(remote));
            assert_eq!(ep.spawn_port, None, "{remote}");
            assert_eq!(ep.base, remote, "{remote}");
        }
        assert_ne!(e(None).base, crate::correct::DEFAULT_URL, "不是理解层 8793");
    }

    #[test]
    fn server_command_uses_path_as_model_id_and_disables_thinking() {
        let dir = Path::new("/d/llm/models/ornith");
        let cmd = server_command(Path::new("/v/bin/mlx_lm.server"), dir, 8798);
        assert_eq!(
            cmd,
            [
                "/v/bin/mlx_lm.server",
                "--model",
                "/d/llm/models/ornith",
                "--host",
                "127.0.0.1",
                "--port",
                "8798",
                "--chat-template-args",
                r#"{"enable_thinking": false}"#,
            ]
        );
        assert_eq!(model_id(dir), cmd[2], "请求里的 model 必须与 --model 同一个字符串");
        assert_eq!(server_bin(Path::new("/v")), Path::new("/v/bin/mlx_lm.server"));
    }

    #[test]
    fn orphan_cmdline_must_match_server_dir_and_port() {
        let dir = Path::new("/d/llm/models/ornith");
        let ok = "/v/bin/python3 /v/bin/mlx_lm.server --model /d/llm/models/ornith --host 127.0.0.1 --port 8798 --chat-template-args {\"enable_thinking\": false}";
        assert!(cmdline_matches(ok, dir, 8798));
        assert!(!cmdline_matches(ok, dir, 879), "端口前缀不算");
        assert!(!cmdline_matches(ok, dir, 8799));
        assert!(!cmdline_matches(ok, Path::new("/d/llm/models/orn"), 8798), "目录前缀不算");
        assert!(!cmdline_matches(&ok.replace("mlx_lm.server", "other"), dir, 8798));
        assert!(!cmdline_matches("", dir, 8798), "进程已不在");
        assert!(!cmdline_matches("/usr/bin/vim --model /d/llm/models/ornith --port 8798", dir, 8798));
    }

    #[test]
    fn pid_file_round_trips_and_rejects_garbage() {
        let dir = Path::new("/d/llm/models/ornith");
        assert_eq!(parse_pid_file(&format_pid_file(123, 8798, dir)), Some((123, 8798, dir.to_path_buf())));
        for bad in ["", "abc\n8798\n/d", "0\n8798\n/d", "123\n\n/d", "123\n8798\n", "123\n8798"] {
            assert_eq!(parse_pid_file(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn probe_body_is_one_token_and_completion_needs_choices() {
        let v: serde_json::Value = serde_json::from_str(&probe_body("/d/ornith")).unwrap();
        assert_eq!(v["max_tokens"], 1);
        assert_eq!(v["model"], "/d/ornith");
        assert!(completion_ok(r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}]}"#));
        assert!(!completion_ok(r#"{"choices":[]}"#));
        assert!(!completion_ok(r#"{"error":"loading"}"#));
        assert!(!completion_ok("OK"));
    }

    #[test]
    fn hf_urls_are_pinned_and_mirror_comes_first() {
        assert_eq!(
            hf_url("https://huggingface.co/", "config.json"),
            "https://huggingface.co/mlx-community/Ornith-1.0-9B-6bit/resolve/a2800933352a607ffbb1f814295fc3ff8e10ad69/config.json"
        );
        assert_eq!(endpoints(None), ["https://huggingface.co"]);
        assert_eq!(endpoints(Some(" ")), ["https://huggingface.co"]);
        assert_eq!(endpoints(Some("https://hf-mirror.com/")), ["https://hf-mirror.com", "https://huggingface.co"]);
        assert_eq!(endpoints(Some("https://huggingface.co")), ["https://huggingface.co"]);
    }

    /// 文件清单 = setup-llm.sh 的 hf_get 列表，sha 与钉死的清单逐个一致。
    #[test]
    fn file_list_matches_setup_script_and_sha_manifest() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = fs::read_to_string(root.join("scripts/setup-llm.sh")).unwrap();
        let listed: Vec<&str> = script
            .lines()
            .filter_map(|l| l.trim().strip_prefix("hf_get "))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        let ours: Vec<&str> = FILES.iter().map(|f| f.name).collect();
        assert_eq!(ours, listed);
        assert!(script.contains(HF_REV) && script.contains(HF_REPO));
        let manifest = fs::read_to_string(root.join("scripts/pins/ornith-1.0-9b-6bit.sha256")).unwrap();
        let pins: std::collections::HashMap<&str, &str> = manifest
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .filter_map(|l| l.split_once("  ").map(|(sha, name)| (name.trim(), sha)))
            .collect();
        assert_eq!(pins.len(), FILES.len());
        for f in FILES {
            assert_eq!(pins.get(f.name), Some(&f.sha256), "{}", f.name);
            assert!(f.bytes > 0);
        }
        let total = total_bytes(FILES);
        assert!((8_000_000_000..8_500_000_000).contains(&total), "{total}");
    }

    #[test]
    fn completeness_needs_exact_sizes_no_symlinks_and_the_marker() {
        let d = tmpdir("complete");
        let files = [mf("a.json", b"abc"), mf("b.bin", b"12345")];
        let names = |v: Vec<&ModelFile>| v.into_iter().map(|f| f.name).collect::<Vec<_>>();
        assert_eq!(names(missing_files(&d, &files)), ["a.json", "b.bin"]);
        fs::write(d.join("a.json"), b"abc").unwrap();
        fs::write(d.join("b.bin"), b"1234").unwrap(); // 短了一字节
        assert_eq!(names(missing_files(&d, &files)), ["b.bin"]);
        fs::write(d.join("b.bin"), b"12345").unwrap();
        assert!(missing_files(&d, &files).is_empty());
        assert!(!verified_complete(&d, &files), "没有标记不算校验过");
        fs::write(d.join(VERIFIED_MARKER), "deadbeef\n").unwrap();
        assert!(!verified_complete(&d, &files), "标记里的 revision 不对不算");
        fs::write(d.join(VERIFIED_MARKER), format!("{HF_REV}\n")).unwrap();
        assert!(verified_complete(&d, &files));
        // 链接不算（哪怕指向内容正确的文件）
        fs::rename(d.join("a.json"), d.join("real")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("a.json")).unwrap();
        assert_eq!(names(missing_files(&d, &files)), ["a.json"]);
        assert!(!verified_complete(&d, &files));
        // 只有 .part 不算
        fs::remove_file(d.join("a.json")).unwrap();
        fs::write(d.join("a.json.part"), b"abc").unwrap();
        assert_eq!(names(missing_files(&d, &files)), ["a.json"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn model_dir_falls_back_to_a_complete_home_copy() {
        let root = tmpdir("choose");
        let (primary, home) = (root.join("data/ornith"), root.join("home/ornith"));
        let files = [mf("a.json", b"abc")];
        assert_eq!(choose_model_dir(&primary, Some(&home), &files), primary, "两边都没有：用数据目录");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("a.json"), b"abc").unwrap();
        assert_eq!(choose_model_dir(&primary, Some(&home), &files), home, "home 那份齐全：不再下一份");
        fs::create_dir_all(&primary).unwrap();
        fs::write(primary.join("a.json"), b"abc").unwrap();
        fs::write(primary.join(VERIFIED_MARKER), HF_REV).unwrap();
        assert_eq!(choose_model_dir(&primary, Some(&home), &files), primary, "数据目录那份校验过：优先");
        assert_eq!(choose_model_dir(&home, Some(&home), &files), home);
        let _ = fs::remove_dir_all(&root);
    }

    /// 走真实的 curl（`file://`，不联网）。
    #[test]
    fn install_verifies_existing_redownloads_bad_and_writes_marker() {
        let root = tmpdir("install");
        let src = root.join("src");
        let dst = root.join("dst/ornith");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let (a, b, c) = (mf("a.json", b"{\"a\":1}"), mf("b.bin", b"weights"), mf("c.bin", b"tokens!"));
        for (f, body) in [(&a, &b"{\"a\":1}"[..]), (&b, b"weights"), (&c, b"tokens!")] {
            fs::write(src.join(f.name), body).unwrap();
        }
        // 已有：a 正确（校验后保留）、b 字节数对但内容错（删掉重下）、c 是链接（拒用、重下）。
        fs::write(dst.join("a.json"), b"{\"a\":1}").unwrap();
        fs::write(dst.join("b.bin"), b"WEIGHTS").unwrap();
        std::os::unix::fs::symlink(src.join("c.bin"), dst.join("c.bin")).unwrap();
        let urls = |f: &str| vec![format!("file://{}", src.join(f).display())];
        let seen = Mutex::new(Vec::new());
        let no = AtomicBool::new(false);
        install_at(&dst, &[a, b, c], &urls, &|v, d, t| seen.lock().unwrap().push((v, d, t)), &no).unwrap();
        assert!(verified_complete(&dst, &[a, b, c]));
        assert_eq!(fs::read(dst.join("b.bin")).unwrap(), b"weights");
        assert!(!fs::symlink_metadata(dst.join("c.bin")).unwrap().file_type().is_symlink());
        assert!(!dst.join("b.bin.part").exists());
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|(v, _, _)| *v), "报过校验进度");
        assert_eq!(seen.last(), Some(&(false, 21, 21)));
        drop(seen);

        // 校验过之后：不再算 sha（换掉内容也认标记——这是有意的信任边界）。
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_rejects_a_bad_download_and_stops_when_cancelled() {
        let root = tmpdir("install-bad");
        let src = root.join("src");
        let dst = root.join("dst/ornith");
        fs::create_dir_all(&src).unwrap();
        let good = mf("c.bin", b"other");
        fs::write(src.join("c.bin"), b"WEIGHT").unwrap(); // 字节数都不对
        let urls = |f: &str| vec![format!("file://{}", src.join(f).display())];
        let no = AtomicBool::new(false);
        assert!(install_at(&dst, &[good], &urls, &|_, _, _| {}, &no).is_err());
        assert!(!dst.join("c.bin").exists() && !dst.join(VERIFIED_MARKER).exists());

        // 已取消：立刻停，不写标记，已有的 .part 保留（续传）。
        fs::write(dst.join("c.bin.part"), b"oth").unwrap();
        let yes = AtomicBool::new(true);
        let e = install_at(&dst, &[good], &urls, &|_, _, _| {}, &yes).unwrap_err();
        assert_eq!(e.downcast_ref::<Fail>(), Some(&Fail::Cancelled));
        assert_eq!(fs::read(dst.join("c.bin.part")).unwrap(), b"oth");
        assert!(!dst.join(VERIFIED_MARKER).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn idle_reap_only_when_idle_long_enough_and_nothing_in_flight() {
        let lim = IDLE_LIMIT;
        assert!(idle_reap_due(0, Some(lim), lim));
        assert!(!idle_reap_due(0, Some(lim - Duration::from_secs(1)), lim));
        assert!(!idle_reap_due(1, Some(lim * 2), lim), "有请求在飞不收");
        assert!(!idle_reap_due(0, None, lim));
    }

    #[test]
    fn every_status_has_text_in_every_language() {
        let mut all = vec![
            Status::Off,
            Status::Verifying { done: 1_000_000_000, total: 8_200_000_000 },
            Status::Downloading { done: 3_100_000_000, total: 8_200_000_000 },
            Status::Starting,
            Status::Ready,
            Status::Idle,
        ];
        for k in [
            FailKind::NoServer,
            FailKind::PortBusy(8798),
            FailKind::Unreachable,
            FailKind::Download,
            FailKind::Disk,
            FailKind::StartFailed,
            FailKind::Exited,
            FailKind::NoDataDir,
        ] {
            all.push(Status::Failed(k));
        }
        for lang in Lang::ALL {
            for s in &all {
                assert!(!status_text(lang, s).is_empty());
            }
        }
        assert!(status_text(Lang::Zh, &all[1]).contains("校验方言模型 1.0/8.2 GB"));
        assert!(status_text(Lang::Zh, &all[2]).contains("3.1/8.2 GB"));
        assert!(status_text(Lang::Zh, &Status::Failed(FailKind::PortBusy(8798))).contains("8798"));
        assert!(status_text(Lang::Zh, &Status::Failed(FailKind::Exited)).contains("进程退出"));
    }
}
