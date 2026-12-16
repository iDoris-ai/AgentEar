//! 自动发现新版本 + 点一下更新（jason 2026-12-16 拍板；不用 Sparkle，自己实现）。
//!
//! ## 行为
//!
//! - 守护进程启动约 30 s 后、之后每 6 小时，查一次 GitHub 的 latest release
//!   （公开接口，**不带任何凭据与用户信息**，User-Agent 只写 `AgentEar/<版本>`，curl 带 `-q` 不读 `~/.curlrc`）。
//!   `update_check: false` 时不自动查，菜单「检查更新」照样能手动查。
//! - 有严格更新的语义化版本（tag 去掉一个前缀 `v`；预发布 / draft 一律忽略）：菜单栏标题加 `⬆`，
//!   菜单出现「更新到 vX.Y.Z」。**只提示，不自动装**——用户点了才装。
//! - 点了之后，后台线程：
//!   1. 下载 `AgentEar-<ver>-macos-arm64.zip`（只认这个名字，版本不带 `v`）到与当前 .app **同一卷**的
//!      暂存目录 `<父目录>/.AgentEar-update-<ver>/`，对 zip 文件本身算 sha256，与 release API 里资产的
//!      `digest`（只认 `sha256:` + 64 位十六进制）比对。**这只证明完整性**（字节 = 这条 release 记录），
//!      挡不住能改 release 的人同时换 zip 和 digest。
//!   2. `ditto -x -k` 解压；**信任决定**：`codesign --verify --strict` 主程序与 `vendor/bin` 每个可执行文件，
//!      各自的 TeamIdentifier 都必须是 `HYAP444FN9`；bundle id 与当前一致；`CFBundleShortVersionString` == tag
//!      （去 `v`）且严格比当前新；最后 `spctl -a -vv` 必须 accepted + `source=Notarized Developer ID`
//!      （离线评估失败也拒绝）。任一不过：删暂存目录、不替换、菜单显示「更新失败（原因）」可重试。
//!   3. 先正常停掉正在进行的录音（等转写完），把换包脚本写到暂存目录（**bundle 外面**），用 `setsid` 脱离本进程的
//!      会话后台跑；本进程走和菜单「退出」同一套收尾后 **exit(0)**。
//!   4. 换包脚本等父进程真的退出（新旧进程不重叠），再：当前包 → 同目录临时名 `.AgentEar-old.app`，
//!      新包 → 原路径；第二步失败就把旧包改回原名；成功就删掉旧包。最后按下面的重启规则拉起
//!      （回滚后也拉起，拉起的是旧版）。
//! - **重启**：只有 `launchctl print gui/<uid>/ai.idoris.agentear` 里的 `pid` 等于本进程，才算开机自启那个 LaunchAgent
//!   实例。托管实例 → 换包脚本换完执行 `launchctl kickstart -k gui/<uid>/ai.idoris.agentear`；不是托管实例 →
//!   换包脚本换完执行 `open -n <原路径>`。**只走一条**，本进程两种情况都 exit(0)。
//!   不用「exit(1) 让 KeepAlive 拉起」：launchd 在进程跑满节流间隔后会**立刻**拉起，抢在换包脚本 rename 之前；
//!   kickstart 由换包脚本在换完之后才发，顺序是确定的。exit(0) 在 `SuccessfulExit=false` 下不会被 launchd 自己拉起。
//! - 下次启动清掉 .app 父目录里残留的暂存目录 `.AgentEar-update-*`（只认这个名字）。
//! - 不做：断电保护、「已站稳」标记、保留旧版、单实例锁（jason 2026-12-16：不要过度防御）。
//! - 不能自更新（不在 .app 里、在 App Translocation 下、父目录不可写）：只提示，点了打开 release 网页。
//! - 当前包的 Team ID 不是 `HYAP444FN9`（自签 / ad-hoc）：TCC 授权钉在旧的签名要求上，换成正式签名后对不上，
//!   菜单项和日志里提示「更新后需到辅助功能里重新勾一次」。**不调用 `tccutil reset`。**
//!
//! `app-store` 功能开关下整个模块不编译（App Store 自己管更新）。
//!
//! ## 测试边界
//!
//! 纯逻辑（版本比较、release JSON 解析、能不能自更新、残留名识别、launchd pid 判读、
//! codesign / spctl 输出判读）都有单测；换包脚本在临时目录里的假 .app 上测成功、回滚、等父进程退出。
//! **不联网、不出声、不碰真实 /Applications。** 真实的下载 → 替换 → 重启链路只能真机验收。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const LATEST_API: &str = "https://api.github.com/repos/iDoris-ai/AgentEar/releases/latest";
/// 不能自更新时点了打开这个页面。
pub const RELEASES_PAGE: &str = "https://github.com/iDoris-ai/AgentEar/releases/latest";
/// 资产下载地址必须以这个前缀开头（GitHub 再 302 到 CDN，curl 会跟）。
const DOWNLOAD_PREFIX: &str = "https://github.com/iDoris-ai/AgentEar/releases/download/";
/// 公开包的 Developer ID Team。
pub const TEAM_ID: &str = "HYAP444FN9";
const CHECK_DELAY: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const API_TIMEOUT_SECS: &str = "15";
/// 换包脚本最多等父进程退出多久（秒）。
const SWAP_WAIT_SECS: u32 = 300;
/// 换包前等录音 / 转写结束最多多久。
const IDLE_WAIT: Duration = Duration::from_secs(180);

pub const UPDATE_PREFIX: &str = ".AgentEar-update-";
/// 换包时旧包的临时名（同目录），换成功就删。
pub const OLD_NAME: &str = ".AgentEar-old.app";
const SWAP_LOG: &str = "update-swap.log";

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// 数据目录（换包日志放这里）。`main` 在守护进程启动时设。
pub fn set_data_root(p: PathBuf) {
    DATA_ROOT.set(p).ok();
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// ———————————————————— 纯逻辑 ————————————————————

/// `v0.33.0` / `0.33.0` → `(0, 33, 0)`。只去掉一个前缀 `v`；只认三段纯数字；
/// 带 `-rc1` / `+build` 的一律 `None`（预发布不算新版）。
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut it = s.split('.');
    let mut n = [0u64; 3];
    for slot in &mut n {
        let part = it.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    if it.next().is_some() {
        return None;
    }
    Some((n[0], n[1], n[2]))
}

/// `candidate` 是否**严格**比 `current` 新。任一边解析不了 = 不新（保守方向：宁可不提示）。
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// 更新失败的原因。封闭枚举：菜单按语言给文案，日志另写细节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailReason {
    /// 下不动 / 查不到。
    Network,
    /// release 里没有 `AgentEar-<ver>-macos-arm64.zip`，或没有 / 不认识 digest。
    NoAsset,
    /// 下载内容 sha256 与 digest 不符（或体积不符）。
    Checksum,
    /// 磁盘不够。
    Disk,
    /// 解压出来的不是一个 `AgentEar.app`。
    BadArchive,
    /// `codesign --verify --strict` 不过。
    Signature,
    /// Team ID 不是 `HYAP444FN9`（主程序或 vendor/bin 里任一个）。
    TeamId,
    /// bundle id 与当前不一致。
    BundleId,
    /// Info.plist 的版本与 tag 不符，或不比当前新。
    Version,
    /// `spctl` 不接受（没公证，或离线评估失败）。
    Notarization,
    /// 换包脚本没起来。
    Replace,
    /// 其他本地文件系统问题。
    Io,
}

/// 一个可安装的资产。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub bytes: u64,
    /// 小写 64 位十六进制。
    pub sha256: String,
}

/// 一个比当前新的 release。`asset` 为 `Err` 时仍然提示有新版，但点了会以 `NoAsset` 失败
/// （「没有 digest 就拒绝」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// 不带 `v` 的版本号，例如 `0.34.0`。
    pub version: String,
    pub asset: Result<Asset, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    UpToDate { latest: String },
    Newer(Release),
}

/// 资产名：只认这一个（版本不带 `v`，与 `scripts/bundle.sh` 一致）。
pub fn asset_name(version: &str) -> String {
    format!("AgentEar-{version}-macos-arm64.zip")
}

/// 解析 `releases/latest` 的响应。draft / prerelease / 版本不新 → `UpToDate`。
pub fn parse_release(json: &str, current: &str) -> Result<Check, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("release JSON 解析失败: {e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or_else(|| "release JSON 里没有 tag_name".to_string())?;
    let flag = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
    if flag("draft") || flag("prerelease") || !is_newer(tag, current) {
        return Ok(Check::UpToDate { latest: tag.to_string() });
    }
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let asset = pick_asset(&v, &version);
    Ok(Check::Newer(Release { version, asset }))
}

fn pick_asset(v: &serde_json::Value, version: &str) -> Result<Asset, String> {
    let want = asset_name(version);
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| "release 里没有 assets".to_string())?;
    let a = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(want.as_str()))
        .ok_or_else(|| format!("release 里没有 {want}"))?;
    let url = a
        .get("browser_download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("{want} 没有下载地址"))?;
    if !url.starts_with(DOWNLOAD_PREFIX) || !url.ends_with(&format!("/{want}")) {
        return Err(format!("{want} 的下载地址不在本仓库 release 下：{url}"));
    }
    let bytes = a.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
    if bytes == 0 {
        return Err(format!("{want} 没有体积"));
    }
    let digest = a
        .get("digest")
        .and_then(|d| d.as_str())
        .ok_or_else(|| format!("{want} 没有 digest，拒绝安装"))?;
    let sha = parse_digest(digest)
        .ok_or_else(|| format!("{want} 的 digest 不是 sha256:<64 位十六进制>：{digest}"))?;
    Ok(Asset { name: want, url: url.to_string(), bytes, sha256: sha })
}

/// `sha256:<64 hex>` → 小写 hex。别的算法 / 长度一律 `None`。
pub fn parse_digest(d: &str) -> Option<String> {
    let hex = d.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hex.to_ascii_lowercase())
}

/// 能不能就地自更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capability {
    /// 可以；附当前 .app 的路径。
    Possible(PathBuf),
    /// 不在 .app 里跑（cargo 跑的开发版）。
    NotBundle,
    /// 在 App Translocation 的临时只读位置下。
    Translocated,
    /// .app 的父目录不可写。
    ParentNotWritable,
}

/// `exe` 必须形如 `<X>.app/Contents/MacOS/<bin>`。
pub fn app_of_exe(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let ok = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app";
    ok.then(|| app.to_path_buf())
}

pub fn capability(exe: &Path, parent_writable: &dyn Fn(&Path) -> bool) -> Capability {
    let Some(app) = app_of_exe(exe) else {
        return Capability::NotBundle;
    };
    if exe.to_string_lossy().contains("/AppTranslocation/") {
        return Capability::Translocated;
    }
    match app.parent() {
        Some(p) if parent_writable(p) => Capability::Possible(app),
        _ => Capability::ParentNotWritable,
    }
}

fn dir_writable(p: &Path) -> bool {
    use std::ffi::CString;
    let Ok(c) = CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: c 是有效的 NUL 结尾路径。
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

pub fn current_capability() -> Capability {
    match std::env::current_exe() {
        Ok(exe) => capability(&exe, &dir_writable),
        Err(_) => Capability::NotBundle,
    }
}

/// 下次启动清掉的暂存目录名：`.AgentEar-update-<…>`。别的名字一律不认。
pub fn is_leftover_name(name: &str) -> bool {
    name.starts_with(UPDATE_PREFIX) && name.len() > UPDATE_PREFIX.len()
}

/// 删 `parent` 里（只这一层）名字匹配的暂存目录。符号链接只删链接本身。返回删了几个。
pub fn cleanup_leftovers(parent: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_leftover_name(name) {
            continue;
        }
        match remove_any(&e.path()) {
            Ok(()) => {
                n += 1;
                log::info!("更新：删掉上次留下的 {name}");
            }
            Err(e) => log::warn!("更新：删 {name} 失败: {e}"),
        }
    }
    n
}

/// 目录整个删；文件 / 符号链接只删它自己（不跟随链接）。
fn remove_any(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    }
}

/// `launchctl print gui/<uid>/<label>` 输出里顶层的 `pid = N`（job 在跑时才有）。
pub fn launchd_pid(print_output: &str) -> Option<i32> {
    print_output
        .lines()
        .find_map(|l| l.strip_prefix("\tpid = "))
        .and_then(|v| v.trim().parse().ok())
}

/// 本进程是不是开机自启那个 LaunchAgent 实例：**只认** launchd 报的 pid 等于本进程。
/// （job 已加载不等于本进程是它：Finder 打开的那一份也能 `launchctl print` 成功。）
pub fn is_launchd_instance(print_output: Option<&str>, my_pid: i32) -> bool {
    print_output.and_then(launchd_pid) == Some(my_pid)
}

/// 结构化签名要求：Apple 根证书链下、叶证书 OU 是 `team` 的 Developer ID 签名。
/// 交给 `codesign --verify --strict -R=<要求>`，按退出码判定，不解析诊断文本。
pub fn team_requirement(team: &str) -> String {
    format!("=anchor apple generic and certificate leaf[subject.OU] = \"{team}\"")
}

fn verify_team(p: &Path) -> Result<(), String> {
    run_capture(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(format!("-R{}", team_requirement(TEAM_ID)))
            .arg(p),
    )
    .map(|_| ())
    .map_err(|e| format!("签名不是 Team {TEAM_ID}: {e}"))
}

/// `spctl -a -vv` 的输出：必须 accepted 且 source=Notarized Developer ID。
pub fn check_spctl(output: &str) -> Result<(), String> {
    let accepted = output.lines().any(|l| l.trim_end().ends_with(": accepted"));
    let notarized = output.lines().any(|l| l.trim() == "source=Notarized Developer ID");
    if accepted && notarized {
        Ok(())
    } else {
        Err(format!("spctl 不接受或不是公证过的 Developer ID：{}", output.trim()))
    }
}

/// 新包的 bundle id / 版本：id 与当前一致；`CFBundleShortVersionString` == tag（已去 `v`）且严格比当前新。
pub fn check_bundle_meta(
    new_id: &str,
    new_version: &str,
    tag_version: &str,
    current_id: &str,
    current_version: &str,
) -> Result<(), FailReason> {
    if new_id != current_id {
        return Err(FailReason::BundleId);
    }
    let tag_version = tag_version.strip_prefix('v').unwrap_or(tag_version);
    if new_version != tag_version || !is_newer(new_version, current_version) {
        return Err(FailReason::Version);
    }
    Ok(())
}

/// 换包脚本。**写到 bundle 外面的暂存目录里跑**：换包时当前 .app 会被搬走，脚本不能在里面。
///
/// 参数：`<父进程 pid> <当前 .app> <新 .app> <旧包临时名> <launchd|open|none> <launchd 目标> <最多等几秒>`。
/// 退出码：0 换好；3 父进程一直没退（什么都没动）；4 新包不在；5 清不掉上次残留的临时名；
/// 6 当前包改不了名；7 新包放不进去（已回滚，或回滚失败时日志写明旧版在哪）。
/// 除 3 以外都会按模式拉起（换好拉新版，没换 / 回滚拉旧版）。
pub const SWAP_SCRIPT: &str = r#"#!/bin/sh
# AgentEar 自更新换包脚本（src/update.rs 写到 bundle 外的暂存目录执行）。
set -u
PID="$1"; CUR="$2"; NEW="$3"; OLD="$4"; MODE="$5"; TARGET="$6"; WAIT="${7:-300}"
log() { echo "[swap $(/bin/date '+%Y-%m-%d %H:%M:%S')] $*"; }
relaunch() {
  case "$MODE" in
    launchd) /bin/launchctl kickstart -k "$TARGET" || log "launchctl kickstart 失败" ;;
    open) /usr/bin/open -n "$CUR" || log "open -n 失败" ;;
    *) : ;;
  esac
}
n=0
while /bin/kill -0 "$PID" 2>/dev/null; do
  n=$((n + 1))
  if [ "$n" -gt $((WAIT * 5)) ]; then log "父进程 $PID 一直没退出，放弃换包"; exit 3; fi
  /bin/sleep 0.2
done
if [ ! -d "$NEW" ] || [ -L "$NEW" ]; then log "新包不在：$NEW"; relaunch; exit 4; fi
if [ -e "$OLD" ] || [ -L "$OLD" ]; then
  /bin/rm -rf "$OLD" || { log "清不掉上次残留的 $OLD"; relaunch; exit 5; }
fi
if ! /bin/mv "$CUR" "$OLD"; then log "当前包改名失败"; relaunch; exit 6; fi
if [ -e "$CUR" ] || [ -L "$CUR" ] || ! /bin/mv "$NEW" "$CUR"; then
  log "新包放不到原路径，回滚"
  if [ ! -e "$CUR" ] && [ ! -L "$CUR" ] && /bin/mv "$OLD" "$CUR"; then
    log "已回滚到旧版"
  else
    log "回滚失败：旧版本在 $OLD"
  fi
  relaunch
  exit 7
fi
log "已换上新包"
/bin/rm -rf "$OLD" || log "删旧包 $OLD 失败（下次手动删）"
relaunch
exit 0
"#;

// ———————————————————— 运行时状态 ————————————————————

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking,
    /// 手动查过、没有新版（只在手动查后显示）。
    UpToDate,
    /// 手动查失败。
    CheckFailed,
    /// 有新版，等用户点。
    Available,
    Installing,
    Failed(FailReason),
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub phase: Phase,
    pub release: Option<Release>,
}

static STATE: Mutex<Snapshot> = Mutex::new(Snapshot { phase: Phase::Idle, release: None });
static INSTALLING: AtomicBool = AtomicBool::new(false);
static CHECKING: AtomicBool = AtomicBool::new(false);
/// 当前包的 Team ID：0 还不知道 / 1 是 HYAP444FN9 / 2 不是（自签、ad-hoc）。
static CURRENT_TEAM: AtomicU8 = AtomicU8::new(0);

pub fn snapshot() -> Snapshot {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_phase(p: Phase) {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).phase = p;
}

/// 菜单栏标题要不要挂 `⬆`：知道有新版就挂（安装中 / 失败可重试时也挂）。
pub fn has_newer() -> bool {
    snapshot().release.is_some()
}

/// 更新后要不要到辅助功能里重新勾一次（当前包不是正式 Developer ID 签名）。
pub fn needs_relogin_hint() -> bool {
    CURRENT_TEAM.load(Ordering::Relaxed) == 2
}

/// 查一次结果落到状态上（纯状态转移，单测覆盖）。
fn apply_check(s: &mut Snapshot, r: Result<Check, String>, manual: bool) {
    if s.phase == Phase::Installing {
        return;
    }
    match r {
        Ok(Check::Newer(rel)) => {
            s.release = Some(rel);
            s.phase = Phase::Available;
        }
        Ok(Check::UpToDate { .. }) => {
            s.release = None;
            s.phase = if manual { Phase::UpToDate } else { Phase::Idle };
        }
        Err(_) => {
            if manual {
                s.phase = Phase::CheckFailed;
            } else if s.phase == Phase::Checking {
                s.phase = if s.release.is_some() { Phase::Available } else { Phase::Idle };
            }
        }
    }
}

/// curl 拿 `releases/latest`。`-q` 让 curl 不读 `~/.curlrc`（那里可能有凭据或额外请求头）。
pub fn fetch_latest_json() -> Result<String, String> {
    let ua = format!("AgentEar/{}", current_version());
    let out = Command::new("/usr/bin/curl")
        .args(["-q", "-fsSL", "--max-time", API_TIMEOUT_SECS, "-A", &ua])
        .args(["-H", "Accept: application/vnd.github+json", LATEST_API])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("启动 curl 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "查新版本失败（curl 退出码 {:?}）: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|_| "响应不是 UTF-8".to_string())
}

/// 查一次（阻塞）。`manual`：用户点的「检查更新」，结果要在菜单上显示。
pub fn check_now(manual: bool) -> Result<Check, String> {
    if CHECKING.swap(true, Ordering::SeqCst) {
        return Err("已经在查了".into());
    }
    {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if manual && s.phase != Phase::Installing {
            s.phase = Phase::Checking;
        }
    }
    let r = fetch_latest_json().and_then(|j| parse_release(&j, current_version()));
    match &r {
        Ok(Check::Newer(rel)) => match &rel.asset {
            Ok(_) => log::info!("更新：发现新版本 v{}（当前 v{}）", rel.version, current_version()),
            Err(e) => log::warn!("更新：发现新版本 v{}，但没有可校验的安装包：{e}", rel.version),
        },
        Ok(Check::UpToDate { latest }) => {
            log::info!("更新：已是最新（当前 v{}，最新 {latest}）", current_version())
        }
        Err(e) => log::warn!("更新：{e}"),
    }
    apply_check(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()), r.clone(), manual);
    CHECKING.store(false, Ordering::SeqCst);
    r
}

/// 菜单「检查更新」。
pub fn check_async() {
    std::thread::spawn(|| {
        let _ = check_now(true);
    });
}

/// 守护进程启动时调：清暂存目录、读当前包的 Team ID、起定时检查线程。
pub fn start_daemon() {
    let app = std::env::current_exe().ok().as_deref().and_then(app_of_exe);
    if let Some(parent) = app.as_deref().and_then(Path::parent) {
        cleanup_leftovers(parent);
    }
    if let Some(app) = app.clone() {
        std::thread::spawn(move || {
            CURRENT_TEAM.store(
                match verify_team(&app) {
                    Ok(()) => 1,
                    Err(e) => {
                        log::warn!(
                            "更新：当前包不是正式 Developer ID 签名（{e}）。从这一版更新到正式包后，\
                             需要到「系统设置 → 隐私与安全性 → 辅助功能」里重新勾一次 AgentEar"
                        );
                        2
                    }
                },
                Ordering::Relaxed,
            );
        });
    }
    std::thread::spawn(|| {
        std::thread::sleep(CHECK_DELAY);
        loop {
            if crate::config::get().update_check {
                let _ = check_now(false);
            } else {
                log::debug!("更新：update_check 关着，不自动查");
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

/// 打开 release 网页（不能自更新时）。
pub fn open_releases_page() {
    if let Err(e) = Command::new("/usr/bin/open").arg(RELEASES_PAGE).spawn() {
        log::error!("打开 release 页面失败: {e}");
    }
}

/// 菜单「更新到 vX.Y.Z」。
pub fn install_async() {
    let Some(rel) = snapshot().release else {
        log::warn!("更新：没有可装的新版本");
        return;
    };
    let app = match current_capability() {
        Capability::Possible(app) => app,
        other => {
            log::info!("更新：不能就地更新（{other:?}），打开 release 页面");
            open_releases_page();
            return;
        }
    };
    if INSTALLING.swap(true, Ordering::SeqCst) {
        log::info!("更新：已经在装了，忽略重复点击");
        return;
    }
    set_phase(Phase::Installing);
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| install(&rel, &app)));
        let r = r.unwrap_or_else(|_| Err((FailReason::Io, "更新线程 panic".into())));
        // 成功时 install 已经让进程退出了，走到这里一定是失败
        if let Err((why, detail)) = r {
            log::error!("更新到 v{} 失败（{why:?}）：{detail}", rel.version);
            set_phase(Phase::Failed(why));
            INSTALLING.store(false, Ordering::SeqCst);
        }
    });
}

type Step<T> = Result<T, (FailReason, String)>;

fn install(rel: &Release, app: &Path) -> Step<()> {
    let asset = rel.asset.clone().map_err(|e| (FailReason::NoAsset, e))?;
    let parent = app.parent().ok_or((FailReason::Io, "当前 .app 没有父目录".into()))?;
    let work = parent.join(format!("{UPDATE_PREFIX}{}", rel.version));
    // 上次没走完的同名暂存目录：整个删掉重来（只删这个名字）。
    if std::fs::symlink_metadata(&work).is_ok() {
        let _ = remove_any(&work);
    }
    std::fs::create_dir(&work).map_err(|e| (FailReason::Io, format!("建暂存目录失败: {e}")))?;
    if needs_relogin_hint() {
        log::warn!("更新：当前包不是正式签名，更新后需要到辅助功能里重新勾一次 AgentEar（不会自动重置授权）");
    }
    let r = stage(rel, &asset, app, &work).and_then(|new_app| hand_over(app, &new_app, &work));
    // hand_over 成功不会返回（进程已退出）
    let _ = remove_any(&work);
    r
}

/// 下载、校验完整性、解压、做信任决定。返回暂存目录里校验过的新包。
fn stage(rel: &Release, asset: &Asset, app: &Path, work: &Path) -> Step<PathBuf> {
    use crate::download::{self, Fail};
    let fail_of = |e: &anyhow::Error| match e.downcast_ref::<Fail>() {
        Some(Fail::Checksum) => FailReason::Checksum,
        Some(Fail::Disk) => FailReason::Disk,
        Some(Fail::Network) | Some(Fail::Cancelled) => FailReason::Network,
        _ => FailReason::Io,
    };
    // zip + 解压后的 .app，留足两倍多。
    download::ensure_space(work, asset.bytes.saturating_mul(3)).map_err(|e| (fail_of(&e), format!("{e:#}")))?;
    let zip = work.join(&asset.name);
    log::info!("更新：下载 {}（{:.0} MB）", asset.name, asset.bytes as f64 / 1e6);
    download::fetch_url(&asset.url, asset.bytes, &zip, &|_| {}, None)
        .map_err(|e| (fail_of(&e), format!("{e:#}")))?;
    download::verify_file(&zip, &asset.sha256, asset.bytes)
        .map_err(|e| (fail_of(&e), format!("完整性校验不过（zip 的 sha256 与 release digest 不符）: {e:#}")))?;
    log::info!("更新：完整性 ✓（zip 的 sha256 与 release digest 一致；这只说明字节没被截断或替换，不代表可信）");

    let out = work.join("x");
    std::fs::create_dir(&out).map_err(|e| (FailReason::Io, format!("建解压目录失败: {e}")))?;
    run_capture(Command::new("/usr/bin/ditto").arg("-x").arg("-k").arg(&zip).arg(&out))
        .map_err(|e| (FailReason::BadArchive, format!("ditto 解压失败: {e}")))?;
    let _ = std::fs::remove_file(&zip);
    let new_app = single_app(&out).map_err(|e| (FailReason::BadArchive, e))?;
    verify_trust(&new_app, app, &rel.version)?;
    log::info!("更新：信任 ✓（签名、Team ID {TEAM_ID}、bundle id、版本 v{}、公证都过了）", rel.version);
    Ok(new_app)
}

/// 解压目录里必须正好一个条目，且是名为 `AgentEar.app` 的真目录（不是符号链接）。
fn single_app(dir: &Path) -> Result<PathBuf, String> {
    let entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("读解压目录失败: {e}"))?
        .flatten()
        .filter(|e| e.file_name() != "__MACOSX")
        .collect();
    if entries.len() != 1 {
        return Err(format!("压缩包里应只有一个 AgentEar.app，实际 {} 个条目", entries.len()));
    }
    let p = entries[0].path();
    if entries[0].file_name() != "AgentEar.app" {
        return Err(format!("压缩包里是 {:?}，不是 AgentEar.app", entries[0].file_name()));
    }
    if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
        return Err("AgentEar.app 不是目录".into());
    }
    Ok(p)
}

/// 要逐个验签 + 核 Team ID 的可执行文件：`Contents/MacOS` 与 `Contents/Resources/vendor/bin` 下
/// 带执行位的普通文件。符号链接一律算失败（不能让链接把校验引到包外）。
pub fn executables_to_check(app: &Path) -> Result<Vec<PathBuf>, String> {
    use std::os::unix::fs::PermissionsExt;
    let mut v = Vec::new();
    for sub in ["Contents/MacOS", "Contents/Resources/vendor/bin"] {
        let dir = app.join(sub);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            if sub == "Contents/MacOS" {
                return Err("新包里没有 Contents/MacOS".into());
            }
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| format!("读 {} 失败: {e}", p.display()))?;
            if m.file_type().is_symlink() {
                return Err(format!("{sub} 里有符号链接 {:?}", e.file_name()));
            }
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                v.push(p);
            }
        }
    }
    if !v.iter().any(|p| p.starts_with(app.join("Contents/MacOS"))) {
        return Err("新包里没有主程序".into());
    }
    v.sort();
    Ok(v)
}

/// 信任决定，顺序固定：先 `codesign --verify --strict` + 每个可执行文件的 Team ID，再 bundle id / 版本，最后 spctl。
fn verify_trust(new_app: &Path, current_app: &Path, tag_version: &str) -> Step<()> {
    run_capture(Command::new("/usr/bin/codesign").args(["--verify", "--strict"]).arg(new_app))
        .map_err(|e| (FailReason::Signature, format!("codesign --verify --strict 不过: {e}")))?;
    verify_team(new_app).map_err(|e| (FailReason::TeamId, format!("AgentEar.app: {e}")))?;
    for exe in executables_to_check(new_app).map_err(|e| (FailReason::BadArchive, e))? {
        let name = exe.strip_prefix(new_app).unwrap_or(&exe).display().to_string();
        run_capture(Command::new("/usr/bin/codesign").args(["--verify", "--strict"]).arg(&exe))
            .map_err(|e| (FailReason::Signature, format!("{name} 验签不过: {e}")))?;
        verify_team(&exe).map_err(|e| (FailReason::TeamId, format!("{name}: {e}")))?;
    }
    let new_id = plist_value(new_app, "CFBundleIdentifier").map_err(|e| (FailReason::BundleId, e))?;
    let cur_id = plist_value(current_app, "CFBundleIdentifier").map_err(|e| (FailReason::BundleId, e))?;
    let new_ver = plist_value(new_app, "CFBundleShortVersionString").map_err(|e| (FailReason::Version, e))?;
    check_bundle_meta(&new_id, &new_ver, tag_version, &cur_id, current_version()).map_err(|why| {
        (why, format!("新包 {new_id} v{new_ver}，当前 {cur_id} v{}，tag v{tag_version}", current_version()))
    })?;
    // spctl 失败（包括离线评估不了）一律拒绝。
    let sp = run_capture(Command::new("/usr/sbin/spctl").args(["-a", "-vv"]).arg(new_app))
        .map_err(|e| (FailReason::Notarization, format!("spctl 不接受（或离线评估不了）: {e}")))?;
    check_spctl(&sp).map_err(|e| (FailReason::Notarization, e))?;
    Ok(())
}

fn plist_value(app: &Path, key: &str) -> Result<String, String> {
    let plist = app.join("Contents/Info.plist");
    let out = Command::new("/usr/libexec/PlistBuddy")
        .arg("-c")
        .arg(format!("Print :{key}"))
        .arg(&plist)
        .output()
        .map_err(|e| format!("读 Info.plist 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!("Info.plist 里读不到 {key}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// 跑命令，要求退出码 0，返回 stdout + stderr（codesign / spctl 把结果写 stderr）。
fn run_capture(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("退出码 {:?}: {}", out.status.code(), text.trim()))
    }
}

fn launchd_target() -> String {
    format!("gui/{}/{}", unsafe { libc::getuid() }, crate::launch_agent::LABEL)
}

fn launchctl_print() -> Option<String> {
    let out = Command::new("/bin/launchctl")
        .arg("print")
        .arg(launchd_target())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 把换包脚本写进暂存目录，用 `setsid` 脱离本进程的会话后台起它。
#[allow(clippy::too_many_arguments)]
pub fn spawn_swap(
    work: &Path,
    parent_pid: u32,
    current_app: &Path,
    new_app: &Path,
    old: &Path,
    mode: &str,
    target: &str,
    wait_secs: u32,
    log_file: Option<&Path>,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let script = work.join("swap.sh");
    std::fs::write(&script, SWAP_SCRIPT)?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
    let out = match log_file {
        Some(f) => std::process::Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(f)?),
        None => std::process::Stdio::null(),
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.arg(&script)
        .arg(parent_pid.to_string())
        .arg(current_app)
        .arg(new_app)
        .arg(old)
        .arg(mode)
        .arg(target)
        .arg(wait_secs.to_string())
        .stdin(std::process::Stdio::null())
        .stderr(match log_file {
            Some(f) => std::process::Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(f)?),
            None => std::process::Stdio::null(),
        })
        .stdout(out);
    // SAFETY: setsid 是 async-signal-safe，fork 之后、exec 之前调用。
    // 新会话 = 新进程组：launchd 在 job 主进程退出时收的是它的进程组，换包脚本得活下来。
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
}

/// 交棒：停录音 → 起换包脚本 → 和菜单「退出」同一套收尾 → exit(0)。只有失败才返回。
fn hand_over(app: &Path, new_app: &Path, work: &Path) -> Step<()> {
    let old = app.parent().ok_or((FailReason::Io, "当前 .app 没有父目录".into()))?.join(OLD_NAME);
    if app == old {
        return Err((FailReason::Replace, format!("当前就是从 {OLD_NAME} 启动的，不能拿它当旧包删")));
    }
    wait_until_idle();
    let me = std::process::id();
    let managed = is_launchd_instance(launchctl_print().as_deref(), me as i32);
    let (mode, target) = if managed { ("launchd", launchd_target()) } else { ("open", String::new()) };
    let log_file = DATA_ROOT.get().map(|r| r.join(SWAP_LOG));
    spawn_swap(work, me, app, new_app, &old, mode, &target, SWAP_WAIT_SECS, log_file.as_deref())
        .map_err(|e| (FailReason::Replace, format!("起不了换包脚本: {e}")))?;
    log::info!(
        "更新：换包脚本已起（{}），本进程收尾后退出；换包过程见 {SWAP_LOG}",
        if managed { "开机自启实例，换完由 launchctl kickstart -k 拉起" } else { "换完 open -n 拉起" }
    );
    crate::sidecar::shutdown();
    crate::talk::shutdown_spawned();
    crate::qwen3::stop_server("更新后重启");
    crate::download::kill_curls();
    std::process::exit(0);
}

/// 正在录音就先正常停掉，再等转写结束（最多 `IDLE_WAIT`）。
fn wait_until_idle() {
    if crate::tray::is_recording() {
        log::info!("更新：先停掉正在进行的录音");
        crate::hotkey::trigger_now();
    }
    let t0 = std::time::Instant::now();
    while crate::tray::is_busy() && t0.elapsed() < IDLE_WAIT {
        std::thread::sleep(Duration::from_millis(200));
    }
    if crate::tray::is_busy() {
        log::warn!("更新：等了 {} 秒录音 / 转写仍没结束，继续更新（未提交的录音下次启动抢救）", IDLE_WAIT.as_secs());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-16 实拉 `releases/latest` 裁剪出来的样子（字段名与结构照抄，去掉无关字段）。
    fn fixture(tag: &str, asset_ver: &str, digest: Option<&str>) -> String {
        let digest = digest.map(|d| format!(r#""digest": "{d}","#)).unwrap_or_default();
        format!(
            r#"{{
  "tag_name": "{tag}", "draft": false, "prerelease": false, "name": "{tag}",
  "assets": [
    {{ "name": "AgentEar-{asset_ver}-macos-arm64.zip.sig", "size": 10, "digest": "sha256:{z}",
       "browser_download_url": "https://github.com/iDoris-ai/AgentEar/releases/download/{tag}/AgentEar-{asset_ver}-macos-arm64.zip.sig" }},
    {{ "name": "AgentEar-{asset_ver}-macos-arm64.zip", "size": 270846679, {digest}
       "browser_download_url": "https://github.com/iDoris-ai/AgentEar/releases/download/{tag}/AgentEar-{asset_ver}-macos-arm64.zip" }}
  ]
}}"#,
            z = "0".repeat(64)
        )
    }
    const SHA: &str = "sha256:ee13e9d142c9c8657887875a217f4f238e8249162332c0ac46b8eff7d175d1ac";

    #[test]
    fn versions_compare_as_semver_and_ignore_prereleases() {
        assert!(is_newer("v0.34.0", "0.33.0"));
        assert!(is_newer("v0.33.1", "0.33.0"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("v0.100.0", "0.99.0"), "按数字比，不按字符串");
        assert!(!is_newer("v0.33.0", "0.33.0"), "相同不算新");
        assert!(!is_newer("v0.32.9", "0.33.0"));
        assert!(!is_newer("v0.34.0-rc1", "0.33.0"), "预发布不算");
        assert!(!is_newer("v0.34", "0.33.0"));
        assert!(!is_newer("v0.34.0.1", "0.33.0"));
        assert!(!is_newer("vv0.34.0", "0.33.0"), "只去一个 v");
        assert!(!is_newer("garbage", "0.33.0"));
        assert_eq!(parse_version("v0.33.0"), Some((0, 33, 0)));
    }

    #[test]
    fn release_json_picks_the_zip_and_its_digest() {
        let c = parse_release(&fixture("v0.34.0", "0.34.0", Some(SHA)), "0.33.0").unwrap();
        let Check::Newer(r) = c else { panic!("应是新版：{c:?}") };
        assert_eq!(r.version, "0.34.0", "tag 去掉 v");
        let a = r.asset.unwrap();
        assert_eq!(a.name, "AgentEar-0.34.0-macos-arm64.zip", "不能挑到 .sig；资产名不带 v");
        assert_eq!(a.bytes, 270846679);
        assert_eq!(a.sha256, &SHA[7..]);
        assert!(a.url.ends_with("/v0.34.0/AgentEar-0.34.0-macos-arm64.zip"));
    }

    #[test]
    fn release_without_digest_is_refused() {
        let Check::Newer(r) = parse_release(&fixture("v0.34.0", "0.34.0", None), "0.33.0").unwrap() else {
            panic!()
        };
        assert!(r.asset.unwrap_err().contains("digest"));
        let sha512 = format!("sha512:{}", "0".repeat(128));
        let short = format!("sha256:{}", "0".repeat(63));
        let nonhex = format!("sha256:{}", "g".repeat(64));
        for bad in ["md5:abc", "sha256:abc", sha512.as_str(), short.as_str(), nonhex.as_str()] {
            let Check::Newer(r) = parse_release(&fixture("v0.34.0", "0.34.0", Some(bad)), "0.33.0").unwrap() else {
                panic!()
            };
            assert!(r.asset.is_err(), "{bad} 不该被接受");
        }
    }

    #[test]
    fn release_with_a_differently_named_asset_has_no_installable_asset() {
        let Check::Newer(r) = parse_release(&fixture("v0.34.0", "0.33.9", Some(SHA)), "0.33.0").unwrap() else {
            panic!()
        };
        assert!(r.asset.is_err(), "资产名必须和 tag 版本对得上");
        let Check::Newer(r) = parse_release(&fixture("v0.34.0", "v0.34.0", Some(SHA)), "0.33.0").unwrap() else {
            panic!()
        };
        assert!(r.asset.is_err(), "资产名里的版本不带 v");
    }

    #[test]
    fn asset_url_outside_this_repo_is_refused() {
        let j = fixture("v0.34.0", "0.34.0", Some(SHA)).replace(
            "https://github.com/iDoris-ai/AgentEar/releases/download/v0.34.0/AgentEar-0.34.0-macos-arm64.zip\"",
            "https://evil.example/AgentEar-0.34.0-macos-arm64.zip\"",
        );
        let Check::Newer(r) = parse_release(&j, "0.33.0").unwrap() else { panic!() };
        assert!(r.asset.is_err());
    }

    #[test]
    fn same_older_draft_and_prerelease_are_up_to_date() {
        let cur = "0.33.0";
        for j in [
            fixture("v0.33.0", "0.33.0", Some(SHA)),
            fixture("v0.32.0", "0.32.0", Some(SHA)),
            fixture("v0.34.0", "0.34.0", Some(SHA)).replace(r#""draft": false"#, r#""draft": true"#),
            fixture("v0.34.0", "0.34.0", Some(SHA)).replace(r#""prerelease": false"#, r#""prerelease": true"#),
            fixture("v0.34.0-beta.1", "0.34.0-beta.1", Some(SHA)),
        ] {
            assert!(matches!(parse_release(&j, cur), Ok(Check::UpToDate { .. })), "{j}");
        }
        assert!(parse_release("not json", cur).is_err());
        assert!(parse_release("{}", cur).is_err());
    }

    #[test]
    fn capability_covers_dev_translocation_and_readonly_parent() {
        let yes = |_: &Path| true;
        let no = |_: &Path| false;
        assert_eq!(
            capability(Path::new("/Applications/AgentEar.app/Contents/MacOS/AgentEar"), &yes),
            Capability::Possible(PathBuf::from("/Applications/AgentEar.app"))
        );
        assert_eq!(
            capability(Path::new("/Users/x/AgentEar/target/release/agentear"), &yes),
            Capability::NotBundle
        );
        assert_eq!(
            capability(
                Path::new("/private/var/folders/xy/T/AppTranslocation/1111-2222/d/AgentEar.app/Contents/MacOS/AgentEar"),
                &yes
            ),
            Capability::Translocated
        );
        assert_eq!(
            capability(Path::new("/Applications/AgentEar.app/Contents/MacOS/AgentEar"), &no),
            Capability::ParentNotWritable
        );
        assert_eq!(
            capability(Path::new("/Applications/AgentEar.app/Contents/Resources/agentear"), &yes),
            Capability::NotBundle,
            "必须在 Contents/MacOS 下"
        );
    }

    #[test]
    fn leftover_names_are_recognized_narrowly() {
        assert!(is_leftover_name(".AgentEar-update-0.34.0"));
        for n in [
            "AgentEar.app",
            OLD_NAME,
            ".AgentEar-update-",
            "AgentEar-update-0.34.0",
            "Safari.app",
            ".DS_Store",
        ] {
            assert!(!is_leftover_name(n), "{n} 不该被当成残留");
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("agentear-update-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn fake_app(dir: &Path, name: &str, marker: &str) -> PathBuf {
        let app = dir.join(name);
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/AgentEar"), marker).unwrap();
        app
    }

    fn marker(app: &Path) -> String {
        std::fs::read_to_string(app.join("Contents/MacOS/AgentEar")).unwrap()
    }

    #[test]
    fn cleanup_removes_only_staging_dirs_in_that_directory() {
        let d = tmp("cleanup");
        std::fs::create_dir_all(d.join(".AgentEar-update-0.34.0/x")).unwrap();
        fake_app(&d, "AgentEar.app", "cur");
        fake_app(&d, "Other.app", "other");
        std::fs::create_dir_all(d.join("sub/.AgentEar-update-0.1.0")).unwrap();
        assert_eq!(cleanup_leftovers(&d), 1);
        assert!(!d.join(".AgentEar-update-0.34.0").exists());
        assert!(d.join("AgentEar.app").exists() && d.join("Other.app").exists());
        assert!(d.join("sub/.AgentEar-update-0.1.0").exists(), "只删这一层");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 跑换包脚本（模式 none：不拉起任何东西），返回退出码。
    fn run_swap(d: &Path, pid: u32, cur: &Path, new: &Path, wait: u32) -> Option<i32> {
        let work = d.join(".AgentEar-update-0.34.0");
        std::fs::create_dir_all(&work).unwrap();
        let log = d.join("swap.log");
        let mut c = spawn_swap(&work, pid, cur, new, &d.join(OLD_NAME), "none", "", wait, Some(&log)).unwrap();
        c.wait().unwrap().code()
    }

    /// 一个已经退出（且已被回收）的 pid。
    fn dead_pid() -> u32 {
        let mut c = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    }

    #[test]
    fn swap_script_replaces_and_deletes_the_old_app() {
        let d = tmp("swap-ok");
        let cur = fake_app(&d, "AgentEar.app", "v1");
        let new = fake_app(&d.join(".AgentEar-update-0.34.0/x"), "AgentEar.app", "v2");
        fake_app(&d, OLD_NAME, "v0"); // 上次没删掉的残留
        assert_eq!(run_swap(&d, dead_pid(), &cur, &new, 5), Some(0));
        assert_eq!(marker(&cur), "v2");
        assert!(!d.join(OLD_NAME).exists(), "换成功就删旧包");
        assert!(!new.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn swap_script_rolls_back_when_the_new_app_cannot_be_moved() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("swap-rollback");
        let cur = fake_app(&d, "AgentEar.app", "v1");
        let locked = d.join("locked");
        let new = fake_app(&locked, "AgentEar.app", "v2");
        // 源目录不可写 → rename 新包失败（EACCES），此时当前包已经被改名
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let code = run_swap(&d, dead_pid(), &cur, &new, 5);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code, Some(7));
        assert_eq!(marker(&cur), "v1", "旧版本回到原路径");
        assert!(!d.join(OLD_NAME).exists());
        assert_eq!(marker(&new), "v2");
        let log = std::fs::read_to_string(d.join("swap.log")).unwrap();
        assert!(log.contains("已回滚"), "{log}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn swap_script_waits_for_the_parent_to_exit() {
        let d = tmp("swap-wait");
        let cur = fake_app(&d, "AgentEar.app", "v1");
        let new = fake_app(&d.join("x"), "AgentEar.app", "v2");
        let mut parent = Command::new("/bin/sleep").arg("1.5").spawn().unwrap();
        let pid = parent.id();
        // 回收要及时：僵尸进程对 kill -0 仍然算活着
        let reaper = std::thread::spawn(move || parent.wait().unwrap());
        let t0 = std::time::Instant::now();
        assert_eq!(run_swap(&d, pid, &cur, &new, 10), Some(0));
        assert!(t0.elapsed() >= Duration::from_millis(1200), "没等父进程就换了：{:?}", t0.elapsed());
        reaper.join().unwrap();
        assert_eq!(marker(&cur), "v2");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn launchd_instance_only_when_its_pid_is_ours() {
        // 嵌套字段放在顶层 pid 之前：只认顶层那一行，不能取第一个出现的 pid
        let out = "gui/501/ai.idoris.agentear = {\n\tactive count = 1\n\tpath = /Users/x/Library/LaunchAgents/ai.idoris.agentear.plist\n\
                   \tendpoints = {\n\t\tpid = 999\n\t}\n\tstate = running\n\n\
                   \tprogram = /Applications/AgentEar.app/Contents/MacOS/AgentEar\n\tpid = 4321\n}\n";
        assert_eq!(launchd_pid(out), Some(4321));
        assert!(is_launchd_instance(Some(out), 4321));
        assert!(!is_launchd_instance(Some(out), 999), "嵌套字段里的 pid 不算");
        assert!(!is_launchd_instance(Some(out), 1234), "job 在跑，但不是本进程（Finder 打开的那份）");
        let not_running = "gui/501/ai.idoris.agentear = {\n\tstate = not running\n\tjob state = exited\n}\n";
        assert!(!is_launchd_instance(Some(not_running), 4321), "job 加载了但没在跑");
        assert!(!is_launchd_instance(None, 4321), "launchctl print 失败 = 没有这个 job");
    }

    #[test]
    fn trust_uses_a_structured_requirement_on_the_team_ou() {
        assert_eq!(
            team_requirement("HYAP444FN9"),
            "=anchor apple generic and certificate leaf[subject.OU] = \"HYAP444FN9\""
        );
        // 信任靠 codesign 按要求验签、看退出码，不解析 `codesign -dv` 的文本
        // （#170 评审：Executable= / Identifier= 里带换行能伪造一行 TeamIdentifier=）。
        // ad-hoc 签名的副本必须被拒；本地跑 codesign，不联网。
        let d = tmp("team-req");
        let exe = d.join("x\nTeamIdentifier=HYAP444FN9");
        std::fs::copy("/bin/echo", &exe).unwrap();
        let signed = Command::new("/usr/bin/codesign").args(["-f", "-s", "-"]).arg(&exe).output().unwrap();
        assert!(signed.status.success(), "ad-hoc 签名失败");
        assert!(verify_team(&exe).is_err(), "ad-hoc 签名（文件名里伪造 TeamIdentifier）必须被拒");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn spctl_must_say_notarized_developer_id() {
        let ok = "/x/AgentEar.app: accepted\nsource=Notarized Developer ID\norigin=Developer ID Application: X (HYAP444FN9)\n";
        assert!(check_spctl(ok).is_ok());
        assert!(check_spctl(&ok.replace("Notarized Developer ID", "Developer ID")).is_err(), "签了没公证");
        assert!(check_spctl("/x/AgentEar.app: rejected\nsource=no usable signature\n").is_err());
    }

    #[test]
    fn bundle_meta_requires_same_id_and_tag_version_newer_than_current() {
        let id = "ai.idoris.agentear";
        assert_eq!(check_bundle_meta(id, "0.34.0", "0.34.0", id, "0.33.0"), Ok(()));
        assert_eq!(check_bundle_meta(id, "0.34.0", "v0.34.0", id, "0.33.0"), Ok(()), "tag 去掉 v 再比");
        assert_eq!(
            check_bundle_meta("ai.idoris.agentear.mas", "0.34.0", "0.34.0", id, "0.33.0"),
            Err(FailReason::BundleId)
        );
        assert_eq!(check_bundle_meta(id, "0.33.5", "0.34.0", id, "0.33.0"), Err(FailReason::Version), "包内版本与 tag 不符");
        assert_eq!(check_bundle_meta(id, "0.33.0", "0.33.0", id, "0.33.0"), Err(FailReason::Version), "不比当前新");
        assert_eq!(check_bundle_meta(id, "0.32.0", "0.32.0", id, "0.33.0"), Err(FailReason::Version));
    }

    #[test]
    fn digest_mismatch_is_rejected_by_the_shared_verifier() {
        let d = tmp("digest");
        let f = d.join("AgentEar-0.34.0-macos-arm64.zip");
        std::fs::write(&f, b"hello").unwrap();
        // sha256("hello")
        let good = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(crate::download::verify_file(&f, good, 5).is_ok());
        let e = crate::download::verify_file(&f, &"0".repeat(64), 5).unwrap_err();
        assert_eq!(e.downcast_ref::<crate::download::Fail>(), Some(&crate::download::Fail::Checksum));
        assert!(!f.exists(), "不符就删掉");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn single_app_requires_exactly_agentear_app() {
        let d = tmp("single");
        assert!(single_app(&d).is_err(), "空目录");
        fake_app(&d, "AgentEar.app", "v2");
        assert!(single_app(&d).is_ok());
        fake_app(&d, "Evil.app", "x");
        assert!(single_app(&d).is_err(), "多一个条目");
        let d2 = tmp("single2");
        fake_app(&d2, "Other.app", "x");
        assert!(single_app(&d2).is_err(), "名字不对");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }

    #[test]
    fn executables_to_check_covers_main_and_vendor_bin_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("exes");
        let app = fake_app(&d, "AgentEar.app", "main");
        let exe = |p: &Path| std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        exe(&app.join("Contents/MacOS/AgentEar"));
        let bin = app.join("Contents/Resources/vendor/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("whisper-cli"), "x").unwrap();
        exe(&bin.join("whisper-cli"));
        std::fs::write(bin.join("README"), "not exec").unwrap();
        let v = executables_to_check(&app).unwrap();
        assert_eq!(v, vec![app.join("Contents/MacOS/AgentEar"), bin.join("whisper-cli")]);
        std::os::unix::fs::symlink("/usr/bin/true", bin.join("sneaky")).unwrap();
        assert!(executables_to_check(&app).is_err(), "符号链接不放过");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn check_results_move_the_state_machine() {
        let rel = Release { version: "0.34.0".into(), asset: Err("x".into()) };
        let mut s = Snapshot { phase: Phase::Idle, release: None };
        apply_check(&mut s, Ok(Check::Newer(rel.clone())), false);
        assert_eq!(s.phase, Phase::Available);
        // 自动查失败：保持已知的新版
        apply_check(&mut s, Err("net".into()), false);
        assert_eq!((s.phase.clone(), s.release.is_some()), (Phase::Available, true));
        // 手动查没有新版：显示「已是最新」
        apply_check(&mut s, Ok(Check::UpToDate { latest: "v0.33.0".into() }), true);
        assert_eq!((s.phase.clone(), s.release.is_none()), (Phase::UpToDate, true));
        // 自动查没有新版：不显示「已是最新」
        apply_check(&mut s, Ok(Check::UpToDate { latest: "v0.33.0".into() }), false);
        assert_eq!(s.phase, Phase::Idle);
        // 手动查失败
        apply_check(&mut s, Err("net".into()), true);
        assert_eq!(s.phase, Phase::CheckFailed);
        // 安装中不被查询结果打断
        s.phase = Phase::Installing;
        s.release = Some(rel);
        apply_check(&mut s, Ok(Check::UpToDate { latest: "v0.33.0".into() }), true);
        assert_eq!((s.phase, s.release.is_some()), (Phase::Installing, true));
    }
}
