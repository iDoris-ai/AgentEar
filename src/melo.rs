//! 播报（宿主 `speak`：每日简报、提醒）的默认引擎：MeloTTS 中英女声。
//!
//! ## 为什么是它
//!
//! jason 拍板：播报引擎两档——**默认 MeloTTS 女声**（轻量），可选 VoxCPM2
//! （现有 HTTP 边车，音色更好、能选方言）。对话模式、`--say`/`--ask` 不走这里。
//!
//! ## 运行方式
//!
//! 不链接任何原生库：每次合成拉一个 sherpa-onnx 的 `sherpa-onnx-offline-tts`
//! 子进程，写一个临时 wav，读回来、过 [`talk::validate_wav`]、删掉。
//! 子进程跑在与 Qwen3 相同的 `sandbox-exec` 禁出站 TCP 配置里（`qwen3::SANDBOX_PROFILE`）。
//!
//! ## 下载
//!
//! 两个下载件都钉死 URL + sha256 + 字节数，不随包分发：
//! 运行时（sherpa-onnx v2.0.4 + onnxruntime 1.17.1 共享库版，只留
//! `bin/sherpa-onnx-offline-tts` 与 `lib/libonnxruntime.1.17.1.dylib`——二进制用
//! `@loader_path/../lib` 找它，所以保持 bin/ lib/ 相对布局）和模型
//! （`vits-melo-tts-zh_en`，⚠️ 包里的 `model.int8.onnx` 只有 133 字节、是坏的，**用 `model.onnx`**）。
//!
//! 安装：`.part` 续传 → 全量 sha（不符即删并报错）→ 解到 `.unpack-<pid>` →
//! 关键文件都在 → 清 quarantine → 原子改名成 `<数据目录>/models/melo/<MELO_VERSION>/`。
//! [`installed`] 的判据 = 关键文件都在（都是普通文件）。curl 子进程走
//! `download::fetch_url`，登记在 `download::kill_curls` 那组槽位里，退出时一并收。
//!
//! ⚠️ 实测参考（2026-12，M 系列）：单句加载约 1.4 s、RTF 约 0.23、峰值约 0.5 GB。
//! **这是一次测量，不是保证。**

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::download::{self, Fail, State};
use crate::talk::{self, TalkLang, TtsEngine};

/// 安装目录名。**换任一下载件 = 改这个串**（旧目录不自动删，同 qwen3 的理由）。
pub const MELO_VERSION: &str = "sherpa-onnx-v2.0.4-melo-zh_en";

/// 一个钉死的下载件。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Asset<'a> {
    pub url: &'a str,
    pub sha256: &'a str,
    pub bytes: u64,
    /// `.part` 用的文件名。
    pub file: &'a str,
    /// 包里的顶层目录（解包时剥掉）。
    pub top: &'a str,
    /// 要解出来的成员（相对顶层目录）。
    pub members: &'a [&'a str],
    /// 解到安装目录下的哪个子目录（"" = 安装目录本身）。
    pub into: &'a str,
}

pub(crate) const RUNTIME: Asset<'static> = Asset {
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-onnxruntime-1.17.1-osx-arm64-shared.tar.bz2",
    sha256: "d115945a6a5cd581f692ff3aaa6d6d649de5979b6e9df263fd2c280141707e75",
    bytes: 30_916_679,
    file: "sherpa-onnx-v2.0.4-onnxruntime-1.17.1-osx-arm64-shared.tar.bz2",
    top: "sherpa-onnx-v2.0.4-onnxruntime-1.17.1-osx-arm64-shared",
    members: &["bin/sherpa-onnx-offline-tts", "lib/libonnxruntime.1.17.1.dylib"],
    into: "",
};

pub(crate) const MODEL: Asset<'static> = Asset {
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/vits-melo-tts-zh_en.tar.bz2",
    sha256: "e58351ed7149f290a54534538badd4077cdbe6fddc964b24d0bee870415d1514",
    bytes: 167_006_755,
    file: "vits-melo-tts-zh_en.tar.bz2",
    top: "vits-melo-tts-zh_en",
    // ⚠️ 不要 model.int8.onnx（133 字节，坏的）。
    members: &[
        "model.onnx",
        "lexicon.txt",
        "tokens.txt",
        "dict",
        "date.fst",
        "phone.fst",
        "number.fst",
        "new_heteronym.fst",
        "LICENSE",
    ],
    into: "model",
};

/// 解包后约占的磁盘（运行时两个文件 ~35 MB + 模型 ~190 MB），预检空间用。
const UNPACKED_BYTES: u64 = 260_000_000;

const BIN: &str = "bin/sherpa-onnx-offline-tts";

/// 安装目录里必须是**普通文件**的关键文件。
const KEY_FILES: &[&str] = &[
    BIN,
    "lib/libonnxruntime.1.17.1.dylib",
    "model/model.onnx",
    "model/lexicon.txt",
    "model/tokens.txt",
    "model/date.fst",
    "model/phone.fst",
    "model/number.fst",
    "model/new_heteronym.fst",
    "model/LICENSE",
    "model/dict/jieba.dict.utf8",
];

// —— 路径 ——

/// `<数据目录>/models/melo/`。
pub fn root() -> Option<PathBuf> {
    download::models_root().map(|r| r.join("melo"))
}

/// `<数据目录>/models/melo/<MELO_VERSION>/`。
pub fn install_dir() -> Option<PathBuf> {
    root().map(|r| r.join(MELO_VERSION))
}

pub(crate) fn installed_at(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) && KEY_FILES.iter().all(|f| real_file_under(dir, f))
}

/// `dir/rel` 是普通文件，且**路径上每一段父目录**都是实体目录（不跟符号链接）。
/// 只看最后一段的话，`bin` 换成指向外部目录的链接也能「通过」，随后会执行外部的同名文件。
fn real_file_under(dir: &Path, rel: &str) -> bool {
    let comps: Vec<_> = Path::new(rel).components().collect();
    let mut p = dir.to_path_buf();
    for (i, c) in comps.iter().enumerate() {
        p.push(c);
        let Ok(m) = fs::symlink_metadata(&p) else { return false };
        let ok = if i + 1 < comps.len() { m.is_dir() } else { m.is_file() };
        if !ok {
            return false;
        }
    }
    !comps.is_empty()
}

/// `create_dir_all`，然后确认这一段是实体目录（不是指向别处的符号链接）。
/// 链接会让下载 / 解包 / 清理落到我们不控制的地方（同 `qwen3::ensure_real_dir` 的理由）。
fn ensure_real_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| io_err(format!("建 {} 失败: {e}", dir.display())))?;
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err(io_err(format!("{} 不是实体目录（符号链接？）", dir.display())));
    }
    Ok(())
}

/// 树里第一个「既不是普通文件、也不是实体目录」的条目（符号链接、设备、FIFO……）。
fn first_non_regular(dir: &Path) -> Option<PathBuf> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Some(dir.to_path_buf()),
    };
    for e in rd.flatten() {
        let p = e.path();
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                if let Some(bad) = first_non_regular(&p) {
                    return Some(bad);
                }
            }
            Ok(m) if m.is_file() => {}
            _ => return Some(p),
        }
    }
    None
}

/// 播报引擎 MeloTTS 装好了没有。只做几次 stat，设置窗口的定时器可以随便调。
/// App Store 版恒为 false（运行时下载可执行文件违反审核指南 2.5.2，同 qwen3）。
pub fn installed() -> bool {
    !cfg!(feature = "app-store") && install_dir().is_some_and(|d| installed_at(&d))
}

// —— 下载状态 ——

#[derive(Clone)]
struct Job {
    /// 1=下载中 2=失败/取消 3=解包中
    phase: u8,
    done: u64,
    total: u64,
    fail: Fail,
    cancel: Arc<AtomicBool>,
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

fn set_job(f: impl FnOnce(&mut Job)) {
    if let Some(j) = JOB.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(j);
    }
}

/// 抢「同时只一个」的下载名额。已在下载 / 解包中返回 None。
fn claim_job() -> Option<Arc<AtomicBool>> {
    let mut job = JOB.lock().unwrap_or_else(|e| e.into_inner());
    if job.as_ref().is_some_and(|j| j.phase == 1 || j.phase == 3) {
        return None;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    *job = Some(Job { phase: 1, done: 0, total: 0, fail: Fail::Io, cancel: cancel.clone() });
    Some(cancel)
}

fn finish_job(r: &Result<PathBuf>) {
    let mut job = JOB.lock().unwrap_or_else(|e| e.into_inner());
    match r {
        Ok(_) => *job = None,
        Err(e) => {
            let f = e.downcast_ref::<Fail>().copied().unwrap_or(Fail::Io);
            if let Some(j) = job.as_mut() {
                j.phase = 2;
                j.fail = f;
            }
        }
    }
}

/// 设置窗口用的下载进度 = [`state`]（下载中带百分比）。
pub fn progress() -> State {
    state()
}

/// 当前状态（同 `qwen3::state` 的语义）：下载中带百分比、解包中报 `Verifying`、
/// 失败 / 取消后若别处已装好则报 `Ready`。
pub fn state() -> State {
    if let Some(job) = JOB.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        match job.phase {
            1 => {
                let pct = job.done.saturating_mul(100).checked_div(job.total).map_or(0, |p| p.min(99) as u8);
                return State::Downloading(pct);
            }
            3 => return State::Verifying,
            2 if !installed() => return State::Failed(job.fail),
            _ => {}
        }
    }
    if installed() {
        State::Ready
    } else {
        State::Absent
    }
}

/// 下载进度：`(已下字节, 总字节)`；没在下载时 None。
pub fn progress_bytes() -> Option<(u64, u64)> {
    JOB.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|j| j.phase == 1)
        .map(|j| (j.done, j.total))
}

/// 后台下载安装。**同时只一个**：已在下载 / 解包中就什么也不做（重复点击、
/// 连着几条播报都会调它）。已装好也不做。
pub fn fetch_async() {
    if cfg!(feature = "app-store") {
        log::info!("MeloTTS 下载：App Store 版不提供，忽略");
        return;
    }
    if installed() {
        return;
    }
    let Some(cancel) = claim_job() else {
        log::info!("MeloTTS 已在下载中，忽略重复请求");
        return;
    };
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| install(&cancel)))
            .unwrap_or_else(|_| Err(anyhow::Error::new(Fail::Io).context("MeloTTS 下载线程 panic")));
        match &r {
            Ok(p) => log::info!("MeloTTS 安装完成：{}", p.display()),
            Err(e) if e.downcast_ref::<Fail>() == Some(&Fail::Cancelled) => {
                log::info!("MeloTTS 下载已取消（已下的部分保留，下次续传）")
            }
            Err(e) => log::error!("MeloTTS 安装失败：{e:#}"),
        }
        finish_job(&r);
    });
}

/// 取消正在进行的下载（≤400 ms 内掐掉 curl，`.part` 保留）。
pub fn cancel() {
    if let Some(j) = JOB.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if j.phase == 1 {
            j.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// 同步安装（`--fetch-melo` 用）。已有下载在跑时报 Busy。
pub fn install_blocking() -> Result<PathBuf> {
    if cfg!(feature = "app-store") {
        bail!("App Store 版不提供 MeloTTS（运行时下载可执行文件违反审核指南 2.5.2）");
    }
    let cancel = claim_job()
        .ok_or_else(|| anyhow::Error::new(Fail::Busy).context("MeloTTS 已在下载中"))?;
    let r = install(&cancel);
    finish_job(&r);
    r
}

fn install(cancel: &AtomicBool) -> Result<PathBuf> {
    let root = root().context("数据目录未初始化")?;
    install_at(&root, &[RUNTIME, MODEL], cancel, &|done, total| {
        set_job(|j| {
            j.done = done;
            j.total = total;
        })
    }, &|| set_job(|j| j.phase = 3))
}

fn io_err(msg: String) -> anyhow::Error {
    anyhow::Error::new(Fail::Io).context(msg)
}

fn part_len(p: &Path) -> u64 {
    fs::symlink_metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0)
}

/// 下载 + 校验 + 解包 + 原子落地。参数化下载件与根目录，测试用 `file://` 假包。
///
/// 返回安装目录。已装好直接返回（不碰网络）。
pub(crate) fn install_at(
    root: &Path,
    assets: &[Asset],
    cancel: &AtomicBool,
    on_progress: &dyn Fn(u64, u64),
    on_unpack: &dyn Fn(),
) -> Result<PathBuf> {
    let dest = root.join(MELO_VERSION);
    if installed_at(&dest) {
        return Ok(dest);
    }
    ensure_real_dir(root)?;
    let staging = root.join("downloads");
    ensure_real_dir(&staging)?;

    // 跨进程互斥（终端的 --fetch-melo 与 .app 同时下）：拿不到就等，等的时候响应取消。
    let _lock = loop {
        match download::FileLock::acquire(&root.join("melo.lock")) {
            Ok(l) => break l,
            Err(e) if e.downcast_ref::<Fail>() == Some(&Fail::Busy) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(anyhow::Error::new(Fail::Cancelled).context("等锁时取消"));
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => return Err(e),
        }
    };
    // 等锁期间可能已被另一个进程装好
    if installed_at(&dest) {
        return Ok(dest);
    }

    let parts: Vec<PathBuf> = assets.iter().map(|a| staging.join(format!("{}.part", a.file))).collect();
    let total: u64 = assets.iter().map(|a| a.bytes).sum();
    let need: u64 = assets
        .iter()
        .zip(&parts)
        .map(|(a, p)| a.bytes.saturating_sub(part_len(p)))
        .sum::<u64>()
        + UNPACKED_BYTES.min(total.saturating_mul(2));
    download::ensure_space(root, need)?;

    let mut base = 0u64;
    on_progress(0, total);
    for (a, part) in assets.iter().zip(&parts) {
        // `.part` 是符号链接 / 目录 → curl 会顺着写到别处；硬链接（nlink > 1）→ curl 会改写
        // 另一个名字下的内容；比目标还大 → 续传永远被拒。三种都先删再下。
        if let Ok(m) = fs::symlink_metadata(part) {
            use std::os::unix::fs::MetadataExt;
            if !m.is_file() || m.nlink() > 1 || m.len() > a.bytes {
                fs::remove_file(part)
                    .or_else(|_| fs::remove_dir_all(part))
                    .map_err(|e| io_err(format!("清理 {} 失败: {e}", part.display())))?;
            }
        }
        if part_len(part) < a.bytes {
            log::info!("下载 {}（{:.1} MB）", a.file, a.bytes as f64 / 1e6);
            download::fetch_url(a.url, a.bytes, part, &|len| on_progress(base + len, total), Some(cancel))?;
        }
        // sha 不符：verify_file 已删 .part，报 Checksum。
        download::verify_file(part, a.sha256, a.bytes).with_context(|| format!("{} 校验失败（已删除）", a.file))?;
        base += a.bytes;
        on_progress(base, total);
    }

    on_unpack();
    // 持锁期间没有别的安装者，上次被杀留下的 `.unpack-*` 都可以清。
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(".unpack-") {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    let tmp = root.join(format!(".unpack-{}", std::process::id()));
    let r = (|| -> Result<()> {
        ensure_real_dir(&tmp)?;
        for (a, part) in assets.iter().zip(&parts) {
            untar(part, a, &tmp.join(a.into), UNTAR_TIMEOUT)?;
        }
        // 包里（含 dict/ 整目录）出现任何符号链接或特殊文件都拒装。
        if let Some(bad) = first_non_regular(&tmp) {
            return Err(io_err(format!("解包结果里有符号链接或特殊文件 {}，拒绝安装", bad.display())));
        }
        if !installed_at(&tmp) {
            let missing: Vec<&str> =
                KEY_FILES.iter().copied().filter(|f| !fs::symlink_metadata(tmp.join(f)).is_ok_and(|m| m.is_file())).collect();
            return Err(io_err(format!("解包后缺关键文件 {missing:?}，上游包结构可能变了")));
        }
        let _ = Command::new("/usr/bin/xattr").arg("-dr").arg("com.apple.quarantine").arg(&tmp).output();
        if crate::qwen3::has_quarantine(&tmp.join(BIN)) {
            return Err(io_err("sherpa-onnx-offline-tts 上的 com.apple.quarantine 清不掉，Gatekeeper 会拦住它".into()));
        }
        if fs::symlink_metadata(&dest).is_ok() {
            fs::remove_dir_all(&dest).map_err(|e| io_err(format!("清理残缺的旧安装失败: {e}")))?;
        }
        fs::rename(&tmp, &dest).map_err(|e| io_err(format!("落地 {} 失败: {e}", dest.display())))?;
        Ok(())
    })();
    if let Err(e) = r {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    download::sync_dir(root);
    for p in &parts {
        let _ = fs::remove_file(p);
    }
    Ok(dest)
}

/// 解包时限。正常两个包在几秒内解完；卡住时杀掉 tar、按失败处理（返回即释放安装锁）。
const UNTAR_TIMEOUT: Duration = Duration::from_secs(120);

/// 只解出 `asset.members`，剥掉顶层目录。bsdtar 默认拒绝绝对路径与 `..`。
fn untar(tarball: &Path, a: &Asset, into: &Path, timeout: Duration) -> Result<()> {
    ensure_real_dir(into)?;
    let mut cmd = Command::new("/usr/bin/tar");
    cmd.arg("-xjf").arg(tarball).arg("-C").arg(into).arg("--strip-components").arg("1");
    for m in a.members {
        cmd.arg(format!("{}/{m}", a.top));
    }
    let (status, stderr) = run_with_deadline(cmd, timeout, &|| false, None)
        .map_err(|e| io_err(format!("解包 {} 失败: {e:#}", a.file)))?;
    if !status.success() {
        return Err(io_err(format!("解包 {} 失败: {}", a.file, stderr.trim())));
    }
    Ok(())
}

/// 合成期间收到停止：子进程已被杀掉。上层据此把这一条报成 Interrupted，**不退回 VoxCPM2**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("合成期间收到停止，已掐掉合成进程")
    }
}

impl std::error::Error for Stopped {}

/// 跑一个子进程到结束，带时限与取消：超时或 `cancelled()` 为真时 SIGKILL 并等它退出。
/// stdout 丢弃，stderr 读到 EOF（防管道写满卡死）后只留末尾约 2000 字节。
/// `pid_slot` 给了就登记 pid（退出路径据此收掉它）。
fn run_with_deadline(
    mut cmd: Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
    pid_slot: Option<&AtomicI32>,
) -> Result<(std::process::ExitStatus, String)> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().with_context(|| format!("启动 {} 失败", cmd.get_program().to_string_lossy()))?;
    let pid = child.id() as i32;
    if let Some(slot) = pid_slot {
        slot.store(pid, Ordering::SeqCst);
    }
    let mut err = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(p) = err.as_mut() {
            let _ = p.read_to_end(&mut s);
        }
        let s = String::from_utf8_lossy(&s).into_owned();
        let mut start = s.len().saturating_sub(2000);
        while !s.is_char_boundary(start) {
            start += 1;
        }
        s[start..].to_string()
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) if cancelled() => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow::Error::new(Stopped));
            }
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow::anyhow!("超时（{:.0}s），已杀掉", timeout.as_secs_f32()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow::anyhow!("等待子进程失败: {e}"));
            }
        }
    };
    if let Some(slot) = pid_slot {
        let _ = slot.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
    let stderr = reader.join().unwrap_or_default();
    Ok((status?, stderr))
}

// —— 合成 ——

/// 正在跑的合成子进程 pid。退出路径（菜单 / 信号 / 重启）经 `talk` 的收尾函数收掉它。
static SYNTH_PID: AtomicI32 = AtomicI32::new(0);

/// 收掉正在跑的合成子进程。**async-signal-safe**（只读原子量 + `kill(2)`）。
pub fn kill_synth_from_signal() {
    let pid = SYNTH_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// 合成超时：按文本长度给，至少 30 s（实测 RTF ~0.23，一个汉字约 0.25 s 音频；
/// 这里每 4 个字符多给 1 s，余量很宽）。
pub(crate) fn synth_timeout(text: &str) -> Duration {
    Duration::from_secs(30 + text.chars().count() as u64 / 4)
}

/// sherpa-onnx-offline-tts 的参数（不含程序本身）。文本放在 `--` 之后：
/// 以 `--` 开头的文本否则会被当成选项（实测 `--5度` → Invalid option）。
pub(crate) fn synth_args(dir: &Path, out: &Path, text: &str) -> Vec<std::ffi::OsString> {
    let m = dir.join("model");
    let fsts = ["date", "phone", "number", "new_heteronym"]
        .iter()
        .map(|n| m.join(format!("{n}.fst")).display().to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut v: Vec<std::ffi::OsString> = vec![
        format!("--vits-model={}", m.join("model.onnx").display()).into(),
        format!("--vits-lexicon={}", m.join("lexicon.txt").display()).into(),
        format!("--vits-tokens={}", m.join("tokens.txt").display()).into(),
        format!("--vits-dict-dir={}", m.join("dict").display()).into(),
        format!("--tts-rule-fsts={fsts}").into(),
        "--num-threads=4".into(),
        format!("--output-filename={}", out.display()).into(),
        "--".into(),
    ];
    v.push(text.into());
    v
}

/// MeloTTS 中英女声。只有一个说话人；泰语不支持（返回错误，上层退回 VoxCPM2）。
pub struct MeloTts {
    dir: PathBuf,
    /// 输出 wav 的目录：数据目录下、0700。**不用共享的 /tmp**——路径出现在进程参数里，
    /// 别的本地用户可以抢先在那个名字上放符号链接，让 sherpa 截断链接目标。
    out_dir: PathBuf,
}

impl MeloTts {
    /// 装好了才有。
    pub fn installed() -> Option<Self> {
        if !installed() {
            return None;
        }
        Some(Self { dir: install_dir()?, out_dir: root()?.join("tmp") })
    }

    #[cfg(test)]
    pub(crate) fn at(dir: PathBuf, out_dir: PathBuf) -> Self {
        Self { dir, out_dir }
    }

    /// 同 [`TtsEngine::synthesize`]，合成期间 `cancelled()` 变真就杀掉 sherpa，返回 [`Stopped`]。
    pub fn synthesize_until(&self, text: &str, lang: TalkLang, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        if lang == TalkLang::Th {
            bail!("MeloTTS 不支持泰语");
        }
        if text.trim().is_empty() {
            bail!("MeloTTS：空文本");
        }
        let out = claim_output(&self.out_dir)?;
        let r = run_synth(&self.dir, &out, text, cancelled);
        let bytes = r.and_then(|()| fs::read(&out).context("读 MeloTTS 输出失败"));
        let _ = fs::remove_file(&out);
        let bytes = bytes?;
        talk::validate_wav(&bytes)?;
        Ok(bytes)
    }
}

impl TtsEngine for MeloTts {
    fn name(&self) -> &'static str {
        "melo"
    }

    fn synthesize(&self, text: &str, lang: TalkLang) -> Result<Vec<u8>> {
        self.synthesize_until(text, lang, &|| false)
    }
}

/// 在 `out_dir`（建成 0700 的实体目录）里用 `create_new`（O_EXCL，不跟链接）先占住一个
/// 新文件（0600），再把路径交给 sherpa。同名已存在（含抢先放的符号链接）直接失败。
pub(crate) fn claim_output(out_dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    ensure_real_dir(out_dir)?;
    fs::set_permissions(out_dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("把 {} 设成 0700 失败", out_dir.display()))?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = out_dir.join(format!(
        "melo-{}-{}-{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&p)
        .with_context(|| format!("占住输出文件 {} 失败", p.display()))?;
    Ok(p)
}

fn run_synth(dir: &Path, out: &Path, text: &str, cancelled: &dyn Fn() -> bool) -> Result<()> {
    let bin = dir.join(BIN);
    let mut cmd = if Path::new(crate::qwen3::SANDBOX_EXEC).exists() {
        let mut c = Command::new(crate::qwen3::SANDBOX_EXEC);
        c.arg("-p").arg(crate::qwen3::SANDBOX_PROFILE).arg(&bin);
        c
    } else {
        log::warn!("系统里没有 sandbox-exec，MeloTTS 直接运行");
        Command::new(&bin)
    };
    cmd.args(synth_args(dir, out, text));
    let started = Instant::now();
    let (status, stderr) = run_with_deadline(cmd, synth_timeout(text), cancelled, Some(&SYNTH_PID))
        .map_err(|e| if e.is::<Stopped>() { e } else { e.context("MeloTTS 合成失败") })?;
    if !status.success() {
        bail!("MeloTTS 退出码 {:?}：{}", status.code(), stderr.trim());
    }
    log::info!("MeloTTS 合成 {:.2}s", started.elapsed().as_secs_f32());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "agentear-melo-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha_of(p: &Path) -> String {
        format!("{:x}", Sha256::digest(fs::read(p).unwrap()))
    }

    /// 造一个与上游布局相同的假包：`<top>/<rel>` 文件（内容随便），再加一个不该被解出的文件。
    fn fake_tar(work: &Path, top: &str, files: &[&str], extra: &str) -> PathBuf {
        let src = work.join(format!("src-{top}"));
        for f in files.iter().chain(std::iter::once(&extra)) {
            let p = src.join(top).join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("fake {f}")).unwrap();
        }
        let out = work.join(format!("{top}.tar.bz2"));
        let st = Command::new("/usr/bin/tar").arg("-cjf").arg(&out).arg("-C").arg(&src).arg(top).status().unwrap();
        assert!(st.success());
        out
    }

    const RT_FILES: &[&str] = &["bin/sherpa-onnx-offline-tts", "lib/libonnxruntime.1.17.1.dylib"];
    const MODEL_FILES: &[&str] = &[
        "model.onnx",
        "lexicon.txt",
        "tokens.txt",
        "dict/jieba.dict.utf8",
        "dict/pos_dict/prob_emit.utf8",
        "date.fst",
        "phone.fst",
        "number.fst",
        "new_heteronym.fst",
        "LICENSE",
    ];

    struct Fake {
        work: PathBuf,
        rt: PathBuf,
        model: PathBuf,
        rt_url: String,
        model_url: String,
        rt_sha: String,
        model_sha: String,
    }

    fn fake(tag: &str, model_files: &[&str]) -> Fake {
        let work = tmpdir(tag);
        let rt = fake_tar(&work, "rt-top", RT_FILES, "bin/sherpa-onnx");
        let model = fake_tar(&work, "model-top", model_files, "model.int8.onnx");
        Fake {
            rt_url: format!("file://{}", rt.display()),
            model_url: format!("file://{}", model.display()),
            rt_sha: sha_of(&rt),
            model_sha: sha_of(&model),
            rt,
            model,
            work,
        }
    }

    fn assets(f: &Fake) -> [Asset<'_>; 2] {
        [
            Asset {
                url: &f.rt_url,
                sha256: &f.rt_sha,
                bytes: fs::metadata(&f.rt).unwrap().len(),
                top: "rt-top",
                file: "rt.tar.bz2",
                ..RUNTIME
            },
            Asset {
                url: &f.model_url,
                sha256: &f.model_sha,
                bytes: fs::metadata(&f.model).unwrap().len(),
                top: "model-top",
                file: "model.tar.bz2",
                ..MODEL
            },
        ]
    }

    #[test]
    fn install_from_local_tarballs_keeps_only_needed_files() {
        let f = fake("ok", MODEL_FILES);
        let root = f.work.join("root");
        let cancel = AtomicBool::new(false);
        let last = Mutex::new((0u64, 0u64));
        let a = assets(&f);
        let dest = install_at(&root, &a, &cancel, &|d, t| *last.lock().unwrap() = (d, t), &|| {}).unwrap();
        assert_eq!(dest, root.join(MELO_VERSION));
        assert!(installed_at(&dest));
        let (d, t) = *last.lock().unwrap();
        assert_eq!(d, t, "进度最终到 100%");
        // 只留需要的：运行时其它二进制、坏的 int8 模型都不该解出来
        assert!(!dest.join("bin/sherpa-onnx").exists());
        assert!(!dest.join("model/model.int8.onnx").exists());
        assert!(dest.join("model/dict/pos_dict/prob_emit.utf8").is_file(), "dict 整个目录要在");
        // .part 与临时目录都清掉
        assert!(fs::read_dir(root.join("downloads")).unwrap().next().is_none());
        assert!(!fs::read_dir(&root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".unpack-")));
        // 已装好：再调不碰网络（源包删了也照样成功）
        fs::remove_file(&f.rt).unwrap();
        install_at(&root, &a, &cancel, &|_, _| {}, &|| panic!("不该再解包")).unwrap();
        let _ = fs::remove_dir_all(&f.work);
    }

    #[test]
    fn sha_mismatch_deletes_part_and_fails() {
        let f = fake("sha", MODEL_FILES);
        let root = f.work.join("root");
        let mut a = assets(&f);
        let bad = "0".repeat(64);
        a[1].sha256 = &bad;
        let e = install_at(&root, &a, &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap_err();
        assert_eq!(e.downcast_ref::<Fail>(), Some(&Fail::Checksum), "{e:#}");
        assert!(!root.join("downloads/model.tar.bz2.part").exists(), "sha 不符的 .part 要删");
        assert!(!installed_at(&root.join(MELO_VERSION)));
        assert!(!root.join(MELO_VERSION).exists());
        let _ = fs::remove_dir_all(&f.work);
    }

    #[test]
    fn missing_key_file_in_package_fails_without_installing() {
        let files: Vec<&str> = MODEL_FILES.iter().copied().filter(|f| *f != "tokens.txt").collect();
        let f = fake("missing", &files);
        let root = f.work.join("root");
        let e = install_at(&root, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap_err();
        assert!(format!("{e:#}").contains("tokens.txt") || format!("{e:#}").contains("解包"), "{e:#}");
        assert!(!root.join(MELO_VERSION).exists(), "不原子落地残缺安装");
        assert!(!fs::read_dir(&root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".unpack-")));
        // 失败返回后安装锁已释放
        assert!(download::FileLock::acquire(&root.join("melo.lock")).is_ok(), "失败后锁要放掉");
        let _ = fs::remove_dir_all(&f.work);
    }

    /// 包里（dict/ 整目录成员里）有符号链接：拒装、清掉临时目录、不落地。
    #[test]
    fn symlink_inside_package_is_rejected() {
        let work = tmpdir("pkglink");
        let rt = fake_tar(&work, "rt-top", RT_FILES, "bin/sherpa-onnx");
        // 手造模型包：dict/ 里放一个指向外部的链接
        let src = work.join("src-model-top");
        for f in MODEL_FILES {
            let p = src.join("model-top").join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "fake").unwrap();
        }
        std::os::unix::fs::symlink("/etc/hosts", src.join("model-top/dict/evil")).unwrap();
        let model = work.join("model-top.tar.bz2");
        assert!(Command::new("/usr/bin/tar").arg("-cjf").arg(&model).arg("-C").arg(&src).arg("model-top").status().unwrap().success());
        let f = Fake {
            rt_url: format!("file://{}", rt.display()),
            model_url: format!("file://{}", model.display()),
            rt_sha: sha_of(&rt),
            model_sha: sha_of(&model),
            rt,
            model,
            work: work.clone(),
        };
        let root = work.join("root");
        let e = install_at(&root, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap_err();
        assert!(format!("{e:#}").contains("符号链接"), "{e:#}");
        assert!(!root.join(MELO_VERSION).exists());
        assert!(!fs::read_dir(&root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".unpack-")));
        let _ = fs::remove_dir_all(&work);
    }

    /// downloads 目录或 melo 根目录是符号链接：拒绝，不往链接目标里写。
    #[test]
    fn symlinked_download_or_root_dir_is_rejected() {
        let f = fake("dirlink", MODEL_FILES);
        let elsewhere = f.work.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        // downloads 是链接
        let root = f.work.join("root");
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("downloads")).unwrap();
        let e = install_at(&root, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap_err();
        assert!(format!("{e:#}").contains("实体目录"), "{e:#}");
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none(), "链接目标里不能多出东西");
        // 根目录本身是链接
        let root2 = f.work.join("root2");
        std::os::unix::fs::symlink(&elsewhere, &root2).unwrap();
        let e = install_at(&root2, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap_err();
        assert!(format!("{e:#}").contains("实体目录"), "{e:#}");
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&f.work);
    }

    /// 硬链接的 `.part`：先删掉再下，另一个名字下的内容不变。
    #[test]
    fn hardlinked_part_is_replaced_not_written_through() {
        let f = fake("hard", MODEL_FILES);
        let root = f.work.join("root");
        fs::create_dir_all(root.join("downloads")).unwrap();
        let victim = f.work.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        fs::hard_link(&victim, root.join("downloads/rt.tar.bz2.part")).unwrap();
        install_at(&root, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep", "curl 不能经硬链接改写别的文件");
        let _ = fs::remove_dir_all(&f.work);
    }

    #[test]
    fn symlinked_part_is_replaced_not_followed() {
        let f = fake("link", MODEL_FILES);
        let root = f.work.join("root");
        fs::create_dir_all(root.join("downloads")).unwrap();
        let victim = f.work.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("downloads/rt.tar.bz2.part")).unwrap();
        install_at(&root, &assets(&f), &AtomicBool::new(false), &|_, _| {}, &|| {}).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me", "curl 不能顺着链接写");
        let _ = fs::remove_dir_all(&f.work);
    }

    #[test]
    fn installed_requires_every_key_file_as_regular_file() {
        let d = tmpdir("keys");
        assert!(!installed_at(&d));
        for k in KEY_FILES {
            let p = d.join(k);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "x").unwrap();
        }
        assert!(installed_at(&d));
        // 父目录换成指向外部的链接（外部有同名普通文件）也不算
        let outside = tmpdir("keys-outside");
        fs::write(outside.join("sherpa-onnx-offline-tts"), "evil").unwrap();
        fs::rename(d.join("bin"), d.join("bin.real")).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("bin")).unwrap();
        assert!(!installed_at(&d), "bin/ 是链接时不能算装好");
        fs::remove_file(d.join("bin")).unwrap();
        fs::rename(d.join("bin.real"), d.join("bin")).unwrap();
        assert!(installed_at(&d));
        let _ = fs::remove_dir_all(&outside);
        // 换成符号链接不算
        let onnx = d.join("model/model.onnx");
        fs::remove_file(&onnx).unwrap();
        std::os::unix::fs::symlink(d.join("model/LICENSE"), &onnx).unwrap();
        assert!(!installed_at(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pinned_assets_match_brief() {
        assert_eq!(RUNTIME.sha256, "d115945a6a5cd581f692ff3aaa6d6d649de5979b6e9df263fd2c280141707e75");
        assert_eq!(RUNTIME.bytes, 30_916_679);
        assert_eq!(MODEL.sha256, "e58351ed7149f290a54534538badd4077cdbe6fddc964b24d0bee870415d1514");
        assert_eq!(MODEL.bytes, 167_006_755);
        assert!(!MODEL.members.contains(&"model.int8.onnx"), "int8 是坏的");
        assert!(MODEL.members.contains(&"model.onnx"));
        for a in [RUNTIME, MODEL] {
            assert!(a.url.starts_with("https://github.com/k2-fsa/sherpa-onnx/releases/download/"));
            assert_eq!(a.sha256.len(), 64);
        }
    }

    #[test]
    fn synth_args_put_text_after_double_dash() {
        let dir = Path::new("/d");
        let args: Vec<String> = synth_args(dir, Path::new("/t/o.wav"), "--5度")
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect();
        let n = args.len();
        assert_eq!(args[n - 2], "--");
        assert_eq!(args[n - 1], "--5度");
        assert!(args.contains(&"--vits-model=/d/model/model.onnx".to_string()));
        assert!(args.contains(&"--vits-dict-dir=/d/model/dict".to_string()));
        assert!(args.contains(&"--num-threads=4".to_string()));
        assert!(args.contains(&"--output-filename=/t/o.wav".to_string()));
        assert!(args.contains(
            &"--tts-rule-fsts=/d/model/date.fst,/d/model/phone.fst,/d/model/number.fst,/d/model/new_heteronym.fst"
                .to_string()
        ));
    }

    #[test]
    fn synth_timeout_grows_with_text_and_has_floor() {
        assert_eq!(synth_timeout(""), Duration::from_secs(30));
        assert_eq!(synth_timeout("你好"), Duration::from_secs(30));
        assert_eq!(synth_timeout(&"字".repeat(400)), Duration::from_secs(130));
    }

    /// 泰语 / 空文本在起进程之前就拒（目录不存在也不会去跑二进制）。
    #[test]
    fn thai_and_empty_are_rejected_before_spawning() {
        let m = MeloTts::at(PathBuf::from("/nonexistent/melo"), PathBuf::from("/nonexistent/melo/tmp"));
        let e = m.synthesize("สวัสดี", TalkLang::Th).unwrap_err();
        assert!(format!("{e}").contains("泰语"));
        assert!(m.synthesize("  ", TalkLang::Zh).is_err());
        assert_eq!(m.name(), "melo");
    }

    /// 输出文件放在数据目录下 0700 的目录里，用 create_new 先占住（0600），名字不重复；
    /// 输出目录是符号链接时拒绝。
    #[test]
    fn output_is_claimed_in_private_dir() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("out");
        let out_dir = d.join("tmp");
        let a = claim_output(&out_dir).unwrap();
        let b = claim_output(&out_dir).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with(&out_dir));
        assert_eq!(fs::metadata(&out_dir).unwrap().permissions().mode() & 0o777, 0o700);
        let m = fs::symlink_metadata(&a).unwrap();
        assert!(m.is_file());
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        // 输出目录是链接 → 拒绝
        let elsewhere = d.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, d.join("linked")).unwrap();
        assert!(claim_output(&d.join("linked")).is_err());
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&d);
    }

    /// 取消：子进程被掐掉，返回 Stopped，pid 槽位清零，不等满时限。
    #[test]
    fn run_with_deadline_kills_on_cancel() {
        let slot = AtomicI32::new(0);
        let t0 = Instant::now();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("30");
        let e = run_with_deadline(cmd, Duration::from_secs(60), &|| t0.elapsed() > Duration::from_millis(150), Some(&slot))
            .unwrap_err();
        assert!(e.is::<Stopped>(), "{e:#}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(slot.load(Ordering::SeqCst), 0);
    }

    /// 超时：子进程被掐掉、按失败处理（tar 解包与合成共用这一段）。
    #[test]
    fn run_with_deadline_kills_on_timeout() {
        let t0 = Instant::now();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("30");
        let e = run_with_deadline(cmd, Duration::from_millis(200), &|| false, None).unwrap_err();
        assert!(!e.is::<Stopped>());
        assert!(format!("{e:#}").contains("超时"), "{e:#}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(UNTAR_TIMEOUT, Duration::from_secs(120));
    }

    /// 二进制不存在时报错、不留临时文件。
    #[test]
    fn missing_binary_is_an_error() {
        let d = tmpdir("nobin");
        let m = MeloTts::at(d.clone(), d.join("tmp"));
        assert!(m.synthesize("你好", TalkLang::Zh).is_err());
        assert!(fs::read_dir(d.join("tmp")).unwrap().next().is_none(), "占住的输出文件要删掉");
        let _ = fs::remove_dir_all(&d);
    }
}
