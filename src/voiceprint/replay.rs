//! 防重放表：`<数据目录>/voiceprint/used.jsonl`，每行 `{"h": <sha256 hex>, "at": <unix秒>}`。
//!
//! **只存归一化转写的 sha256，不存原文**——日志和磁盘上都不出现口令内容。
//! 归一化 = `commands::normalize`（去标点空白、小写）再过 [`super::numerals::to_arabic`]
//! （中文数字转阿拉伯数字），所以「二十七号」和「27号」算同一句。
//!
//! `mark_used` 时顺手清掉窗口外的过期行，表不会无限长。
//! 文件权限 0600（和 profile.json 同一级敏感）。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn path_of(data_root: &Path) -> PathBuf {
    data_root.join("voiceprint").join("used.jsonl")
}

/// 归一化 + 中文数字转阿拉伯数字，得到参与哈希的文本。
pub fn normalize_for_hash(text: &str) -> String {
    // 和规则判定用同一个预处理：两处不一致时，同一句换个停顿就能换一个哈希
    super::rule::prepare_for_judge(text)
}

/// 防重放表的跨进程锁（阻塞）：终端里的 CLI 和 .app 守护进程共用一个数据目录，
/// 「查没用过 → 记成用过」必须在同一把锁里，否则两边同时通过同一句。
struct TableLock(fs::File);

impl TableLock {
    fn acquire(data_root: &Path) -> Result<Self> {
        use std::os::unix::io::AsRawFd;
        let dir = data_root.join("voiceprint");
        fs::create_dir_all(&dir).with_context(|| format!("建 {} 失败", dir.display()))?;
        let p = dir.join("used.lock");
        let f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&p)
            .with_context(|| format!("建 {} 失败", p.display()))?;
        // SAFETY: fd 来自上面刚打开、由 self 持有的 File，在锁的生命周期内有效。
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            anyhow::bail!("锁防重放表失败: {}", std::io::Error::last_os_error());
        }
        Ok(Self(f))
    }
}

impl Drop for TableLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: self.0 还没被 drop，fd 有效。
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn hash_of(normalized: &str) -> String {
    format!("{:x}", Sha256::digest(normalized.as_bytes()))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize)]
struct Row {
    h: String,
    at: u64,
}

/// 读全表。**有一行坏数据就整表不可用（返回 Err）**：跳过坏行等于把那一句从
/// 防重放表里悄悄删掉（fail open），读不了就不放行——和 `is_used` 对 I/O 错误
/// 的处理一致。空行（含文件末尾的换行）不算坏行。
fn read_rows(data_root: &Path) -> Result<Vec<Row>> {
    let p = path_of(data_root);
    let raw = match fs::read_to_string(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("读 {} 失败", p.display())),
    };
    let mut rows = Vec::new();
    for (no, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        // 只报行号，不把原始行拼进错误：错误链会进日志。
        let r = serde_json::from_str::<Row>(line).with_context(|| {
            format!("{} 第 {} 行是坏行，整表不可用", p.display(), no + 1)
        })?;
        rows.push(r);
    }
    Ok(rows)
}

fn write_rows(data_root: &Path, rows: &[Row]) -> Result<()> {
    let dir = data_root.join("voiceprint");
    fs::create_dir_all(&dir).with_context(|| format!("建 {} 失败", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("设 {} 权限 0700 失败", dir.display()))?;
    let p = path_of(data_root);
    let tmp = p.with_file_name(format!("used.jsonl.tmp.{}", std::process::id()));
    let mut body = String::new();
    for r in rows {
        body.push_str(&serde_json::to_string(r).context("序列化防重放行失败")?);
        body.push('\n');
    }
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
        f.write_all(body.as_bytes()).with_context(|| format!("写 {} 失败", tmp.display()))?;
        f.sync_all().with_context(|| format!("落盘 {} 失败", tmp.display()))?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设 {} 权限 0600 失败", tmp.display()))?;
    fs::rename(&tmp, &p).with_context(|| format!("落盘 {} 失败", p.display()))?;
    Ok(())
}

/// 这句（归一化后）在 `window_days` 天窗口内用过没有。
pub fn is_used(data_root: &Path, text: &str, window_days: u32) -> Result<bool> {
    let h = hash_of(&normalize_for_hash(text));
    let now = now_unix();
    let window_secs = window_days as u64 * 86_400;
    for r in read_rows(data_root)? {
        if r.h == h && now.saturating_sub(r.at) <= window_secs {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 记一句用过的口令，并顺手清掉窗口外的过期行（表长期不增长）。
///
/// 返回 `false` = 拿到锁之后发现这句**已经**在窗口里（另一个进程刚用过），没有记、
/// 调用方应当按重放处理。查与记在同一把锁里，两个进程不会同时放行同一句。
pub fn mark_used(data_root: &Path, text: &str, window_days: u32) -> Result<bool> {
    let _lock = TableLock::acquire(data_root)?;
    let h = hash_of(&normalize_for_hash(text));
    let now = now_unix();
    let window_secs = window_days as u64 * 86_400;
    let mut rows = read_rows(data_root)?;
    if rows.iter().any(|r| r.h == h && now.saturating_sub(r.at) <= window_secs) {
        return Ok(false);
    }
    rows.retain(|r| now.saturating_sub(r.at) <= window_secs);
    rows.push(Row { h, at: now });
    write_rows(data_root, &rows)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_in_and_out() {
        let tmp = crate::testutil::tmpdir("vp-replay");
        assert!(!is_used(&tmp, "打开客厅的灯", 30).unwrap());
        mark_used(&tmp, "打开客厅的灯", 30).unwrap();
        assert!(is_used(&tmp, "打开客厅的灯", 30).unwrap(), "窗口内用过");
        assert!(!is_used(&tmp, "打开卧室的灯", 30).unwrap(), "另一句话没用过");
        // 归一化：标点空白不影响
        assert!(is_used(&tmp, "打开客厅的灯。", 30).unwrap(), "标点不影响归一化");
        // 中文数字和阿拉伯数字算同一句
        mark_used(&tmp, "密码是二十七", 30).unwrap();
        assert!(is_used(&tmp, "密码是27", 30).unwrap(), "中文数字转阿拉伯后应命中同一哈希");
        // 窗口外：造一条 31 天前的记录
        let p = path_of(&tmp);
        let old = Row {
            h: hash_of(&normalize_for_hash("很久以前的口令")),
            at: now_unix() - 31 * 86_400,
        };
        fs::write(&p, format!("{}\n", serde_json::to_string(&old).unwrap())).unwrap();
        assert!(!is_used(&tmp, "很久以前的口令", 30).unwrap(), "31 天前的超出 30 天窗口");
        assert!(is_used(&tmp, "很久以前的口令", 31).unwrap(), "窗口放宽到 31 天又命中");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn mark_cleans_expired_rows_and_stores_only_hash() {
        let tmp = crate::testutil::tmpdir("vp-replay-clean");
        let old = Row {
            h: hash_of(&normalize_for_hash("过期口令")),
            at: now_unix() - 40 * 86_400,
        };
        let dir = tmp.join("voiceprint");
        fs::create_dir_all(&dir).unwrap();
        fs::write(path_of(&tmp), format!("{}\n", serde_json::to_string(&old).unwrap())).unwrap();

        mark_used(&tmp, "新口令", 30).unwrap();
        let raw = fs::read_to_string(path_of(&tmp)).unwrap();
        assert!(!raw.contains("过期口令"), "只存哈希，原文绝不落盘");
        assert!(!raw.contains("新口令"), "新口令也只存哈希");
        assert_eq!(raw.lines().count(), 1, "过期行在 mark 时被清掉");
        let meta = fs::metadata(path_of(&tmp)).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o600,
            "防重放表必须 0600"
        );
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_bad_row_makes_the_whole_table_unavailable() {
        let tmp = crate::testutil::tmpdir("vp-replay-badrow");
        let dir = tmp.join("voiceprint");
        fs::create_dir_all(&dir).unwrap();
        // 一行好行 + 一行坏行：不能跳过坏行继续用，整表 Err（fail closed）
        let good = Row {
            h: hash_of(&normalize_for_hash("旧口令")),
            at: now_unix(),
        };
        fs::write(
            path_of(&tmp),
            format!("{}\n不是JSON的一行\n", serde_json::to_string(&good).unwrap()),
        )
        .unwrap();
        assert!(is_used(&tmp, "新口令", 30).is_err(), "有坏行 is_used 必须 Err");
        assert!(mark_used(&tmp, "新口令", 30).is_err(), "有坏行 mark_used 也必须 Err");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn marking_the_same_sentence_twice_reports_the_second_as_used() {
        let tmp = crate::testutil::tmpdir("vp-replay-twice");
        assert!(mark_used(&tmp, "桌子二十七", 30).unwrap());
        assert!(!mark_used(&tmp, "桌子27", 30).unwrap(), "锁里再查一次：第二次不记、报已用");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path_of(&tmp)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&tmp).ok();
    }
}
