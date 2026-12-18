//! AgentEar M1：按快捷键录音 → raw 落盘 → 转写 → 剪贴板。
//!
//! 范围严格限定在 `docs/milestones.md` 的 M1：不含 LLM、标签路由、TTS。
//! M1 恰好绕开了 AEC 和无边界流式 raw 语义两个难点——快捷键的按下/再按
//! 天然给出段边界，每次录音就是一个有头有尾的文件对象。**不要在 M1 里
//! 提前引入 TTS 或无边界流。**

mod a3;
mod a3_pair;
mod asr;
mod builtin_download;
mod builtin_models;
mod download;
mod engine;
mod audio;
mod config;
mod commands;
mod correct;
mod cue;
mod deliver;
mod dialect;
mod dialect_llm;
mod host;
mod hotkey;
mod i18n;
mod index;
mod kb;
mod label;
mod launch_agent;
mod melo;
#[cfg(feature = "app-store")]
mod mas;
#[cfg(feature = "mas-probe")]
mod mas_probe;
mod paste;
mod qwen3;
mod route;
mod session;
mod sidecar;
mod store;
mod talk;
mod terms;
mod input_timings;
mod timings;
mod translate;
mod tray;
// 自更新（发现新版 + 点一下更新）。App Store 版由 App Store 管更新，整个编译掉。
#[cfg(not(feature = "app-store"))]
mod update;
// 声纹引擎（CAM++ ONNX，纯 Rust）。接入在下一个 PR。
#[allow(dead_code)]
mod voiceprint;

use crate::kb::KbSink;

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::{Duration, Instant};

enum State {
    Idle,
    Recording {
        session: store::Session,
        recorder: audio::Recorder,
        started: Instant,
        /// 这一段录音用哪个引擎转，**在按下录音键那一刻就定死**。
        ///
        /// 菜单说的是「下次录音生效」，那就得说到做到：录到一半时用户
        /// 改了识别语言、或者泰语模型刚好下载完成自动切了过去，
        /// 都不该改变**这一段**音频的去向。不快照的话，`finish` 是在
        /// 录音结束后才读配置的，那时读到的已经是新值了。
        asr_lang: asr::AsrLang,
        /// 按下录音键那一刻的口令门快照（grok 复核 #164 High）：松键时与它取并集，
        /// 录音中待确认过期 / 附着 Agent24 作废了本地待确认，这一轮照样截下。
        gate_at_press: voiceprint::session::GateSnapshot,
        /// 声纹场景自动开的麦（录入 / 验证一次 / 口令确认）：带端点检测，说完自动停。
        /// 按键开的麦为 None——行为与原来一样。
        auto: Option<AutoRec>,
    },
}

/// 一段自动开麦录音的状态。
struct AutoRec {
    purpose: voiceprint::automic::Purpose,
    ep: voiceprint::automic::Endpointer,
}

/// 本程序认识的所有 `--flag`（含只在子命令里被 `flag_value` 取值的那些）。
/// 新增子命令/选项时必须同步这里，否则会被当成「未知参数」拒掉（exit 2）。
const KNOWN_FLAGS: &[&str] = &[
    "--a3-socket", "--a3-token-file", "--action", "--add-command", "--add-command-wav",
    "--agent24-pair", "--agent24-startup", "--ask", "--asr-backend", "--asr-bench", "--body",
    "--briefing-say", "--check-update", "--classify", "--commands", "--confirm", "--cue", "--cue-wav", "--debug-keys",
    "--diagnose", "--fetch-melo", "--fetch-qwen3", "--fetch-thai", "--gap-ms", "--help", "--hold", "--host", "--json", "--lang",
    "--last", "--mas-probe", "--mas-probe-run", "--match-command", "--name", "--no-auto-paste",
    "--no-stream", "--only", "--rate", "--reindex", "--repeat", "--replay-kb", "--reply",
    "--run-command", "--runs", "--say", "--search", "--talk-turn", "--text", "--timings", "--to",
    "--transcribe", "--translate", "--url", "--value", "--version",
    "--voiceprint-enroll", "--voiceprint-fetch", "--voiceprint-rule", "--voiceprint-score",
    "--voiceprint-verify",
];

const USAGE: &str = "用法: agentear [子命令]\n\
无参数 = 启动常驻守护进程（Finder 启动 .app 也是无参数）。\n\
\n\
  --version, -V            打印版本\n\
  --help, -h               打印本说明\n\
  --diagnose               环境自检（权限、音频设备、ASR 依赖）\n\
  --check-update           查一次 GitHub 上有没有新版本，只打印结果（不安装）\n\
  --transcribe <wav>       离线转写（--lang th|auto）\n\
  --talk-turn <wav>        完整一轮对话（ASR -> LLM -> TTS）\n\
  --ask <文字> / --say <文字>   文字问答 / 只测 TTS\n\
  --briefing-say <文字> [--lang zh|en|th]   按宿主播报同一个播放器合成并播放\n\
  --translate <文字> --to en|zh|th\n\
  --voiceprint-fetch       下载声纹模型\n\
  --voiceprint-enroll <a.wav> <b.wav> <c.wav>…   录入声纹（至少 3 段）\n\
  --voiceprint-rule [规则]   设置口令规则（不跟值 = 只报告是否已设，不打印内容）\n\
  --voiceprint-verify <wav> [--text <转写>]      验证一段录音（过 exit 0，否则 exit 1）\n\
  --voiceprint-score <a.wav> <b.wav>   只打印两段的声纹余弦（调试用）\n\
  --classify <文字>        给文字分类\n\
  --search <词> / --reindex / --replay-kb   知识库检索与重建\n\
  --commands / --add-command / --match-command / --run-command   语音指令表\n\
  --timings                分段耗时统计\n\
  --fetch-thai / --fetch-qwen3 <0.6b|1.7b>  预下载模型\n\
  --fetch-melo             下载播报引擎 MeloTTS 并合成一句冒烟（不播放）\n\
  --asr-bench <wav,...>    ASR 后端基准\n\
  --cue <name>             试听提示音\n\
  --debug-keys             打印修饰键事件\n";

/// 在任何副作用（日志文件、数据目录、麦克风、热键）之前处理 `--version`/`--help`/未知 `--xxx`。
/// 返回 `Some(退出码)` 表示应立即退出。单横线参数（如 Finder 注入的 `-psn_…`）不管。
fn early_cli(args: &[String]) -> Option<i32> {
    let rest = &args[1.min(args.len())..];
    // `--mas-probe-run <command> [args…]` 把其后的全部参数转发给子进程：从它开始的部分不归这里管。
    let rest = match rest.iter().position(|a| a == "--mas-probe-run") {
        Some(i) => &rest[..=i],
        None => rest,
    };
    if rest.iter().any(|a| a == "--version" || a == "-V") {
        println!("agentear {}", env!("CARGO_PKG_VERSION"));
        return Some(0);
    }
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return Some(0);
    }
    for a in rest {
        if let Some(body) = a.strip_prefix("--") {
            if body.is_empty() {
                continue;
            }
            let name = format!("--{}", body.split('=').next().unwrap_or(""));
            if !KNOWN_FLAGS.contains(&name.as_str()) {
                eprintln!("未知参数: {a}\n运行 agentear --help 查看用法");
                return Some(2);
            }
        }
    }
    None
}

fn main() -> Result<()> {
    {
        let early: Vec<String> = std::env::args().collect();
        if let Some(code) = early_cli(&early) {
            std::process::exit(code);
        }
    }
    init_logging();

    let args: Vec<String> = std::env::args().collect();
    // 一次性子命令结束时收掉它拉起的 Qwen3 常驻服务（守护进程不会走到 Drop）。
    let _qwen3_server_guard = qwen3::ServerGuard;
    // 信号处理**在所有子命令之前**就装上：`--transcribe` 这类命令在常驻模式下也会
    // 拉起 speech-server，被 Ctrl+C / kill 打断时要把它一起收掉（守护进程之后会再装一次，幂等）。
    sidecar::install_signal_handlers();

    // 只查不装：没有无人确认的 CLI 安装入口（装只能从菜单点）。不需要 ASR、不读配置。
    if args.iter().any(|a| a == "--check-update") {
        std::process::exit(check_update_cli());
    }

    let vendor = vendor_root()?;
    log::debug!("vendor 目录: {}", vendor.display());

    // MAS 沙箱探针：只在 mas-probe 构建（本机原型）里存在，提审构建不含；放在一切配置/数据目录副作用之前。
    #[cfg(feature = "mas-probe")]
    {
        if args.iter().any(|a| a == "--mas-probe") {
            std::process::exit(mas_probe::run_probe(&vendor));
        }
        if let Some(i) = args.iter().position(|a| a == "--mas-probe-run") {
            std::process::exit(mas_probe::run_probe_run(&args[i + 1..]));
        }
    }

    // 泰语链路的加载冒烟跑在下载线程上，那里拿不到下面这个 `asr` 实例，
    // 所以 vendor 路径单独存一份。必须在任何可能触发下载的东西之前设好。
    asr::set_vendor(vendor.clone());

    // 数据目录和配置要在**所有子命令之前**就绪：`--transcribe --lang th`
    // 得能找到下载好的泰语模型（在数据目录里），也得读得到配置。
    // 早期版本把这两步放在子命令后面，于是离线转写永远走默认配置——
    // 那种错很难发现，因为默认配置恰好是大多数情况下对的那个。
    let data_root = data_root()?;
    download::set_data_root(data_root.clone());
    builtin_download::set_paths(vendor.clone(), data_root.clone());
    timings::init(&data_root);
    // 术语表在**启动时**就确保存在，不等到第一次纠错。
    //
    // 早先只在纠错路径里 load，而纠错默认是关的——于是「首次启动写入默认表」
    // 这条规格实际上从没发生过：用户想去编辑术语表，会发现文件根本不在。
    // 失败只记日志，不阻断启动（同 config 的策略）。
    let _ = terms::load(&data_root);
    let cfg = config::load(&data_root);

    // 引擎指纹要在对账之前设好——`download::is_installed` 拿它判断
    // 「验过这个模型的引擎，是不是现在这一个」。
    match asr::engine_fingerprint() {
        Some(id) => {
            log::debug!("泰语引擎指纹 {id}");
            download::set_engine_id(id);
        }
        None => log::debug!("vendor 里没有泰语引擎，泰语功能不可用"),
    }

    // **配置和实际安装状态对账。**
    //
    // 后端选择：命令行 `--asr-backend` 优先于配置，配置优先于默认。
    //
    // 命令行能覆盖是为了排障——「换个引擎试试」不该逼用户先改配置再改回来，
    // 和 `--lang` 是同一个理由。
    // `mut`：T3.5.9 方案 B-lite 的 `Note` 分支会把它 pin 住（一次性 CLI 在
    // 恢复空档里只在内存里退回 builtin，不碰磁盘，见下面）。
    let mut pinned_backend = args.iter().any(|a| a == "--asr-backend");
    let backend = if pinned_backend {
        let v = flag_value(&args, "--asr-backend").ok_or_else(|| {
            anyhow::anyhow!(
                "--asr-backend 后面要跟后端名（{}）",
                engine::AsrBackend::NAMES.join(" / ")
            )
        })?;
        engine::AsrBackend::parse_cli(v)?
    } else {
        cfg.asr_backend
    };

    // 预下载 Qwen3-ASR（设置窗口那条路的命令行版，也是排障入口：能看到完整的失败原因）。
    // **只装，不选**——同 `--fetch-thai`。放在引擎对账之前：配置里选着 Qwen3
    // 而还没装好时，下面的对账会退回 SenseVoice，这条命令不该被那个挡住。
    if args.iter().any(|a| a == "--fetch-qwen3") {
        let m = match flag_value(&args, "--fetch-qwen3") {
            Some(v) if !v.starts_with("--") => qwen3::Qwen3Model::parse_cli(v)?,
            _ => cfg.qwen3_model,
        };
        if qwen3::is_ready(m) {
            println!("✅ {} 已安装（{}）", m.label(), qwen3::root().map(|r| r.display().to_string()).unwrap_or_default());
            return Ok(());
        }
        println!(
            "下载 {}（模型 {:.0} MB{}）…",
            m.label(),
            m.total_bytes() as f64 / 1e6,
            if qwen3::runtime_installed() {
                String::new()
            } else {
                format!(" + speech-swift {} 运行时 99 MB", qwen3::SPEECH_VERSION)
            }
        );
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d2 = done.clone();
        let progress = std::thread::spawn(move || {
            while !d2.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some((a, b)) = qwen3::progress_bytes(m) {
                    if b > 0 {
                        eprint!("\r  {:>5.1}%  {:.0} / {:.0} MB   ", a as f64 * 100.0 / b as f64, a as f64 / 1e6, b as f64 / 1e6);
                    }
                } else if matches!(qwen3::state(m), download::State::Verifying) {
                    eprint!("\r  校验 + 断网冒烟中……                ");
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
        let t0 = Instant::now();
        let r = qwen3::install_blocking(m);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = progress.join();
        eprintln!();
        r?;
        println!("✅ {} 已安装（{:.0}s）。到菜单「设置…→ 语音识别」选用它", m.label(), t0.elapsed().as_secs_f64());
        return Ok(());
    }

    // T3.5.9 方案 B-lite 的升级空档：模型权重还在（用户确实装过），只是
    // speech-swift 运行时的版本号变了（`qwen3::SPEECH_VERSION` 现在带
    // `-agentear.<修订号>` 后缀），所以 `runtime_installed()` 判「没装」。
    // 这**不是**「用户从没装过」——那种情况下面的退回仍然要发生（不能让
    // 升级直接把守护进程卡死），但额外在后台静默补下运行时（只有 99 MB 量级，
    // 模型不会重新下），装好后自动换回 speech_swift，不需要用户再去设置里点一次。
    //
    // ⚠️ **PR #106 评审阻塞项**：判据不能只看 `cfg.asr_backend ==
    // SpeechSwift`——下面几行就会把它持久化改写成 `builtin`（为了让 preflight
    // 在这一轮能过），如果下一次启动只认 `asr_backend`，这条「其实是在恢复」
    // 的线索会在它被改写的那一刻起永久丢失：进程被杀、崩溃，或者升级后第一次
    // 调用恰好是一次性 CLI 且没跑完下载，往后就再也没有人会去后台补那 99 MB
    // 了。改成跨启动的持久标记（[`qwen3::read_recovering_marker`]），判断逻辑
    // 收进 [`qwen3::recovery_decision`] 这个纯函数（真值表见它的测试）。
    //
    // 只在真的要用 ASR 的调用路径上判断（守护进程 / `--transcribe` 之类）：
    // `--match-command --json` 这种不碰音频的宿主契约入口不该因为这个顺带
    // 读一次标记文件。
    let qwen3_recovery_marker = qwen3::read_recovering_marker();
    // 标记在的话跟着标记走（可能是上一次恢复没跑完的那个模型，不一定是当前
    // 配置选的那个）；没有标记就看当前配置——这是「首次发现空档」的情形。
    let qwen3_recovery_model = qwen3_recovery_marker.unwrap_or(cfg.qwen3_model);
    let qwen3_recovery_gap = !qwen3::is_ready(qwen3_recovery_model)
        && qwen3::model_installed(qwen3_recovery_model)
        && !qwen3::runtime_installed();
    // 只有空手（无子命令）启动的那个进程才是长驻守护进程；带了任何子命令 flag
    // 的调用（包括 `--asr-backend` 这种纯修饰符）一次性跑完就退出，等不到
    // 下载跑完，不该在这种进程里起下载线程（PR #106 评审阻塞项的一部分）。
    //
    // ⚠️ `args` 是 `std::env::args()` 的全量结果，**第 0 项永远是程序自己的
    // 路径**——`args.is_empty()` 对任何调用都恒为 false，这里原来就是这么写的，
    // 复现的时候当场抓到（守护进程被误判成「带子命令」，整条 Download 路径
    // 永远走不到，见 PR #106 这次 commit 的描述）。判「没有子命令」要看
    // `args.len() <= 1`。
    let qwen3_is_daemon = args.len() <= 1;
    // 恢复判定与后端对账独立于「要不要跑 preflight」：`--diagnose`/`--fetch-thai`
    // 跳过 preflight，但仍要像 base 一样保留 speech_swift 并写恢复标记。
    let qwen3_recovery = if needs_asr_preflight(&args) || reconciles_asr_backend(&args) {
        qwen3::recovery_decision(
            qwen3_recovery_gap,
            qwen3_recovery_marker.is_some(),
            cfg.asr_backend == engine::AsrBackend::SpeechSwift,
            qwen3_is_daemon,
            qwen3::is_ready(qwen3_recovery_model),
        )
    } else {
        qwen3::RecoveryAction::None
    };
    match qwen3_recovery {
        qwen3::RecoveryAction::None | qwen3::RecoveryAction::SwitchBack => {}
        qwen3::RecoveryAction::Note => {
            log::info!(
                "{} 的运行时还缺（升级空档，或上一次恢复被打断）：一次性命令不发起下载，记下标记交给下次守护进程启动去后台补",
                qwen3_recovery_model.label()
            );
            if let Err(e) = qwen3::write_recovering_marker(qwen3_recovery_model) {
                log::warn!("写升级恢复标记失败（不影响这一轮，但可能导致下次启动漏掉重试）：{e:#}");
            }
        }
        qwen3::RecoveryAction::Download => {
            log::info!(
                "{} 的模型权重还在，但 speech-swift 运行时版本已更新到 {}（或上一次恢复被打断）：后台补下运行时……",
                qwen3_recovery_model.label(),
                qwen3::SPEECH_VERSION
            );
            if let Err(e) = qwen3::write_recovering_marker(qwen3_recovery_model) {
                log::warn!("写升级恢复标记失败（不影响这一轮退回 SenseVoice，但进程被打断后下一次可能不会自动重试）：{e:#}");
            }
            tray::note_qwen3_runtime_recovering(qwen3_recovery_model);
            qwen3::start(qwen3_recovery_model, tray::on_qwen3_runtime_recovered);
        }
    }

    // 配置里选着 Qwen3-ASR，但它现在用不了（没下载、被删了、或者下到一半），
    // 而 PATH 上也没有老的 brew 版 speech：不对账的话下面的 preflight 会让
    // **整个守护进程起不来**。宁可退回随包的 SenseVoice 并把原因写清楚——
    // 录音是这个程序的本职，不能因为一个可选后端没装好就全挂。
    let backend = if qwen3_recovery == qwen3::RecoveryAction::SwitchBack {
        // FU-21：上一次恢复在「运行时装好」与「回切」之间被打断，直接回切，不下载。
        log::info!(
            "{} 的运行时已装好但上次没来得及换回 speech_swift：现在换回",
            qwen3_recovery_model.label()
        );
        tray::switch_back_after_interrupted_recovery(qwen3_recovery_model);
        engine::AsrBackend::SpeechSwift
    } else if qwen3_recovery == qwen3::RecoveryAction::Note && !pinned_backend {
        // 一次性 CLI 处在恢复空档：这一轮**只在内存里**退回 builtin（靠 pin
        // 住这个进程的后端选择），完全不碰 config.json——持久化交给上面已经
        // 写的标记，不是靠改 asr_backend（PR #106 评审阻塞项：改了
        // asr_backend 会在下一次启动把「这其实是在恢复」这条线索冲掉）。
        //
        // ⚠️ `&& !pinned_backend`（PR #106 评审第 3 轮 Low 项）：用户用
        // `--asr-backend speech_swift` 显式指定过后端时**不要**悄悄换成
        // SenseVoice——跟下面那条老的 fallback 分支同一个语义：显式指定
        // 就不静默降级，运行时不在就让 `preflight` 报清楚的错误退出，
        // 而不是假装它换成了别的引擎（用户会看到转写用了他没选的后端）。
        log::warn!(
            "  运行时还没补好；这次启动只在内存里退回随包的 SenseVoice，不改写配置（交给下次守护进程启动去后台补）"
        );
        pinned_backend = true;
        engine::AsrBackend::Builtin
    } else if qwen3_recovery == qwen3::RecoveryAction::Note {
        // 上面同样的空档，但用户显式 `--asr-backend speech_swift` 锁死了后端：
        // 尊重这个显式选择，不覆盖——运行时缺失的话，下面 preflight 该怎么
        // 报错还是怎么报错（和「从没装过」时显式指定的报错路径一致）。
        log::info!(
            "  {} 处在升级恢复空档（后台已经在补），但 --asr-backend 显式锁死了后端，不悄悄换成 SenseVoice",
            qwen3_recovery_model.label()
        );
        backend
    } else if !pinned_backend
        && backend == engine::AsrBackend::SpeechSwift
        && !qwen3::is_ready(cfg.qwen3_model)
        && std::process::Command::new("speech").arg("--help").output().is_err()
    {
        if qwen3_recovery == qwen3::RecoveryAction::Download {
            log::warn!(
                "  运行时还没下完，这次启动先用随包的 SenseVoice；装好后下一轮自动换回 {}",
                cfg.qwen3_model.label()
            );
        } else {
            log::warn!(
                "配置里选的是 {}，但它还没装好，PATH 上也没有 speech",
                cfg.qwen3_model.label()
            );
            log::warn!("  已退回随包的 SenseVoice。要用它：菜单「设置…→ 语音识别」选它就会下载");
        }
        config::update(|c| c.asr_backend = engine::AsrBackend::Builtin);
        engine::AsrBackend::Builtin
    } else {
        backend
    };
    let cfg = config::get();

    // 配置里写着泰语，但模型可能已经被删了、被换过、或者当初压根没装完。
    // 不对账的话，菜单只是不显示勾，而**每一次录音都会走泰语分支然后失败**，
    // 错误只出现在日志里——用户看到的是「按了键，什么都没出来」。
    // 宁可退回自动（那条链路的模型随包走，一定在），并把原因写清楚。
    //
    // ⚠️ **这条对账只对 builtin 成立。** speech_swift 的泰语走 Qwen3-ASR，
    // 根本不用 `download::THAI` 那个 whisper 模型——如果不加这个前置判断，
    // 用 speech_swift + 泰语的用户会在每次启动时被**持久化地**改回自动识别，
    // 而原因（"泰语模型不可用"）跟他选的后端毫无关系。
    let backend_needs_thai_model = backend == engine::AsrBackend::Builtin;
    let cfg = if backend_needs_thai_model
        && cfg.asr_lang == asr::AsrLang::Thai
        && !download::is_installed(&download::THAI)
    {
        // 「没装好」涵盖三种：模型不在、模型坏了、**以及引擎换了**——
        // 升级把 whisper-cli 换成不兼容的版本时，旧的冒烟结果不再作数
        // （安装记录绑定了引擎指纹）。三种的处置一样：退回自动。
        log::warn!("配置里选的是泰语，但泰语模型现在不可用（缺失、损坏，或引擎已更换）");
        log::warn!("  已退回自动识别。要用泰语：菜单「识别语言 → ไทย」，或跑 --fetch-thai");
        config::update(|c| c.asr_lang = asr::AsrLang::Auto);
        config::get()
    } else {
        cfg
    };

    // 守护进程与离线子命令共用这一个引擎：**每轮按配置分派**（设置窗口里切换即时生效）；
    // `--asr-backend` 显式指定时锁死不跟配置走。
    let asr = engine::build_dynamic(pinned_backend.then_some(backend), &vendor, Some(&data_root))?;
    // **构造成功 ≠ 依赖齐全。** `build` 只是造对象，
    // speech_swift 甚至根本不碰 vendor——不跑 preflight 的话，
    // `speech` 没装也能把守护进程起起来，直到第一次录完音才失败，
    // 而那时候用户已经对着麦克风说完话了。
    //
    // ⚠️ **只处理文字、不碰音频的子命令跳过这一步**（T6.1.1）：`--match-command --json`
    // 是给宿主（Agent24）的冻结契约入口，宿主调它不该取决于 ASR 装没装好——
    // 早先它排在这里之后，没有 vendor 的机器上直接报「缺少 ASR 依赖文件」退出。
    if needs_asr_preflight(&args) {
        let lang_for_preflight = transcribe_lang(&args, cfg.asr_lang)?;
        match asr.preflight(lang_for_preflight) {
            Ok(()) => log::debug!("ASR 后端 = {}，依赖检查通过", asr.name()),
            // 守护进程（无子命令）：模型未就绪不是致命错误——继续起 GUI/托盘，
            // 让用户看到「识别模型尚未准备」，而不是直接退出看不到界面。
            // 真正用到 ASR 时（worker 转写路径）再报一次这个错误。
            Err(e) if args.len() <= 1 && is_model_pair_not_ready(&e) => {
                log::warn!(
                    "ASR 后端 {} 依赖检查未通过，守护进程继续启动，识别暂不可用: {e:#}",
                    asr.name()
                );
            }
            Err(e) => {
                return Err(e).with_context(|| format!("ASR 后端 {} 依赖检查失败", asr.name()));
            }
        }
    } else {
        log::debug!("这个子命令不需要 ASR，跳过依赖检查");
    }

    // 离线转写一个已有的 wav，不占麦克风，用于验证 ASR 链路。
    //
    // `--lang th` 可以在不改配置的情况下试泰语链路——排查「是模型的问题还是
    // 录音的问题」时，不该逼用户先去菜单里改设置再改回来。
    // ⚠️ 用 position 找，**不要写 `args[1] == "--transcribe"`**。
    //
    // 这是踩出来的：加了 `--asr-backend` 之后，
    // `--asr-backend speech_swift --transcribe x.wav` 这种写法会让
    // `args[1]` 变成 `--asr-backend`，于是**整个分支被跳过、程序静默变成守护进程**——
    // 用户看到的是菜单栏帮助，而不是转写结果，也没有任何报错。
    // 静默降级比报错难查得多，所以子命令的识别必须与参数顺序无关。
    if let Some(ti) = args.iter().position(|a| a == "--transcribe") {
        let wav = flag_value(&args, "--transcribe")
            .ok_or_else(|| anyhow::anyhow!("--transcribe 后面要跟 wav 路径"))?
            .to_string();
        let _ = ti;
        // 取 `--lang` **紧跟着的那个值**，不是「参数里出现过 th 就算」——
        // 后者会把 `--transcribe th.wav` 里的文件名当成语言选择。
        // 写错了就报错退出，不静默用配置里的值：排障时最怕的就是
        // 「我明明指定了泰语」而它其实走了别的引擎。
        // 与上面 preflight 用的是同一个解析（`transcribe_lang`），
        // 这里只是再查一遍当前配置，不会得到不同的语言。
        let lang = transcribe_lang(&args, config::get().asr_lang)?;
        let t0 = Instant::now();
        let t = asr.transcribe(std::path::Path::new(&wav), lang)?;
        // 离线转写也走一遍纠错，否则「开了纠错但效果不对」这类问题
        // 只能靠反复录音来复现。配置关着就跳过，行为和守护进程一致。
        if cfg.correct_terms && !t.text.is_empty() {
            let url = cfg.llm_url.as_deref().unwrap_or(correct::DEFAULT_URL);
            // 同 --classify：只探不拉，但必须探，否则门控会挡下一切
            sidecar::probe(url);
            let tb = terms::load(&data_root);
            if let Some(fixed) = correct::Corrector::with_terms(url, &tb).correct(&t.text) {
                if fixed != t.text {
                    println!("{fixed}");
                    eprintln!("（纠错前：{}）", t.text);
                    eprintln!(
                        "（语种 {}，耗时 {:.2}s）",
                        t.lang.as_deref().unwrap_or("?"),
                        t0.elapsed().as_secs_f32()
                    );
                    return Ok(());
                }
            }
        }
        println!("{}", t.text);
        eprintln!(
            "（语种 {}，耗时 {:.2}s）",
            t.lang.as_deref().unwrap_or("?"),
            t0.elapsed().as_secs_f32()
        );
        return Ok(());
    }

    // **开发/验收用**：同一个进程里轮流切换识别引擎（SenseVoice / Qwen3 0.6B / 1.7B ×
    // 逐次 / 常驻），每种跑 N 轮，打印每轮耗时与文字（TSV）。
    //
    // 两个用途：① 证明「设置里一切换，下一轮就生效」——这里切换走的就是
    // `config::update`，引擎是守护进程同一个 `Dispatch`，不重启进程；
    // ② 给高资源档的准入条件提供实测数（`docs/benchmarks-asr-zh-en.md` 的 T3.5.6 一节）。
    // ⚠️ 会改写 config.json（结束时恢复原值）——请配 `AGENTEAR_DATA` 指向临时目录跑。
    if args.iter().any(|a| a == "--asr-bench") {
        // 可以给逗号分隔的多段 wav，第 N 轮用第 N 段（循环）。**长度各不相同**才复现得出
        // 常驻服务的内存累积（v0.26.2）——同一段反复转，Metal 缓存会被复用、看不出涨。
        let wavs: Vec<String> = flag_value(&args, "--asr-bench")
            .ok_or_else(|| anyhow::anyhow!("--asr-bench 后面要跟 wav 路径"))?
            .split(',')
            .map(str::to_string)
            .collect();
        let runs: usize = flag_value(&args, "--runs").and_then(|v| v.parse().ok()).unwrap_or(5);
        let saved = config::get();
        let combos: Vec<(&str, engine::AsrBackend, qwen3::Qwen3Model, bool)> = vec![
            ("sensevoice", engine::AsrBackend::Builtin, qwen3::Qwen3Model::Small, false),
            ("qwen3-0.6b-oneshot", engine::AsrBackend::SpeechSwift, qwen3::Qwen3Model::Small, false),
            ("qwen3-0.6b-resident", engine::AsrBackend::SpeechSwift, qwen3::Qwen3Model::Small, true),
            ("qwen3-1.7b-oneshot", engine::AsrBackend::SpeechSwift, qwen3::Qwen3Model::Large, false),
            ("qwen3-1.7b-resident", engine::AsrBackend::SpeechSwift, qwen3::Qwen3Model::Large, true),
        ];
        println!("combo\trun\tsecs\tchild_maxrss_mb\tserver_footprint_mb\ttext");
        let only = flag_value(&args, "--only").map(str::to_string);
        // 跑的过程出错也要先把 config.json 恢复了再报错（PR #93 评审 Nit：
        // 原来 `?` 直接返回，配置会停在最后一个 combo 上）。
        let bench = (|| -> Result<()> {
            for (name, backend, model, resident) in combos {
                if only.as_deref().is_some_and(|o| o != name) {
                    continue;
                }
                if backend == engine::AsrBackend::SpeechSwift && !qwen3::is_ready(model) {
                    eprintln!("跳过 {name}：{} 没装", model.label());
                    continue;
                }
                config::update(|c| {
                    c.asr_backend = backend;
                    c.qwen3_model = model;
                    c.qwen3_resident = resident;
                });
                if !resident {
                    qwen3::stop_server("bench 切到逐次调用");
                }
                for run in 1..=runs {
                    let t0 = Instant::now();
                    let wav = &wavs[(run - 1) % wavs.len()];
                    input_timings::begin_asr();
                    let t = asr.transcribe(std::path::Path::new(wav), asr::AsrLang::Auto)?;
                    // FU-36：Dispatch 在 Qwen3 失败时会静默退回 SenseVoice，那一行的数字就不是
                    // 这个 combo 的了。如实标注为失败、不把 SenseVoice 的数字记在 Qwen3 名下。
                    if backend == engine::AsrBackend::SpeechSwift && input_timings::take_fallback() {
                        println!("{name}\t{run}\tFAILED\t-\t-\tQwen3 转写失败，Dispatch 已退回 SenseVoice，本 combo 无有效数据（原因见日志）");
                        eprintln!("{name} 第 {run} 轮 Qwen3 失败（已退回 SenseVoice），跳过该 combo 余下轮次");
                        break;
                    }
                    let secs = t0.elapsed().as_secs_f64();
                    // 逐次调用的峰值：子进程的 ru_maxrss（macOS 单位是字节）。
                    // 它是「所有已回收子进程里最大的那个」，所以 combo 按内存从小到大排。
                    let child = unsafe {
                        let mut ru: libc::rusage = std::mem::zeroed();
                        libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru);
                        ru.ru_maxrss as f64 / 1048576.0
                    };
                    // 常驻服务看 phys_footprint，不看 RSS：它的大头在 Metal 缓冲区，
                    // `ps` 的 RSS 只报几十 MB（v0.26.2 之前这一列就是这么少算的）。
                    let server = qwen3::server_pid()
                        .and_then(qwen3::footprint_bytes)
                        .map(|b| format!("{:.0}", b as f64 / 1048576.0))
                        .unwrap_or_else(|| "-".into());
                    println!("{name}\t{run}\t{secs:.3}\t{child:.0}\t{server}\t{}", t.text.replace('\t', " "));
                }
            }
            // `--hold <秒>`：跑完后进程再挂一会儿，用来实测空闲回收（常驻服务到点自己退）
            if let Some(h) = flag_value(&args, "--hold").and_then(|v| v.parse::<u64>().ok()) {
                let t0 = Instant::now();
                while t0.elapsed() < std::time::Duration::from_secs(h) {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    eprintln!("hold {:>4}s  server_pid={:?}", t0.elapsed().as_secs(), qwen3::server_pid());
                }
            }
            Ok(())
        })();
        qwen3::stop_server("bench 结束");
        config::update(|c| {
            c.asr_backend = saved.asr_backend;
            c.qwen3_model = saved.qwen3_model;
            c.qwen3_resident = saved.qwen3_resident;
        });
        bench?;
        return Ok(());
    }

    // 先把泰语模型下下来，不必等到在菜单里点。
    //
    // 存在的理由有三个：想在有网的时候提前下好；菜单那条路出问题时的
    // 备用入口；以及排障时能看到完整的失败原因——菜单里只显示
    // 「失败（网络）」五个字，这里能看到 curl 的退出码。
    if args.iter().any(|a| a == "--fetch-thai") {
        println!("下载泰语模型（{:.0} MB）…", download::THAI.bytes as f64 / 1e6);
        // **只装，不选。** 这条命令的语义是「先把模型下好」，
        // 不该顺手改掉用户的识别语言——预下载和「我要开始用泰语」
        // 是两件事。选择留给菜单（或用户自己改配置）。
        download::start(&download::THAI, asr::verify_thai_model, || {});
        // 下载跑在后台线程上，这里等它。**每秒打一次进度**——
        // 574 MB 在慢网上要十几分钟，一个不动的光标会让人以为卡死了。
        loop {
            match download::state(&download::THAI) {
                download::State::Downloading(pct) => {
                    print!("\r  {pct}%   ");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                }
                download::State::Ready => {
                    println!("\r  ✅ 已安装。到菜单「识别语言 → ไทย」选用它");
                    return Ok(());
                }
                download::State::Failed(f) => {
                    println!();
                    anyhow::bail!("下载失败：{f}（详情见日志）");
                }
                download::State::Verifying => {
                    print!("\r  验证中……");
                    use std::io::Write;
                    std::io::stdout().flush().ok();
                }
                download::State::Absent => {
                    // 线程刚起来还没把状态置上，再等一轮
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    // 从 `kb/` 全量重建 L2 索引。
    //
    // 索引是**可以随便删的**（ADR-0003 §7：L2 必须能从 L1 全量重建），
    // 这条命令就是那个「重建」。schema 改了、索引写坏了、
    // 手工往 `kb/` 里加过文件，跑一次就对上了。
    if args.iter().any(|a| a == "--reindex") {
        let kb_root = cfg.kb_root(&data_root);
        let mut ix = index::Index::open(&data_root)?;
        let (n, skipped) = ix.rebuild(&data_root, &kb_root)?;
        println!("已索引 {n} 篇（跳过 {skipped} 个不是 AgentEar 写的 Markdown）→ {}",
                 data_root.join("derived/index.sqlite").display());
        return Ok(());
    }

    // 全文检索。
    if args.iter().any(|a| a == "--search") {
        let q = args_after(&args, "--search").join(" ");
        let ix = index::Index::open(&data_root)?;
        let hits = ix.search(&q, 20)?;
        if hits.is_empty() {
            // 空索引和「真的没有」是两回事，别让用户以为东西丢了
            let total = ix.count().unwrap_or(0);
            println!("没有命中。（索引里共 {total} 篇{}）", if total == 0 { "，先跑一次 --reindex" } else { "" });
            return Ok(());
        }
        for h in &hits {
            // **按字符切，不按字节。** `created` 可能是从磁盘读来的脏数据
            // （坏时间戳会被原样加引号存进 front matter），里面有多字节字符时
            // 按字节切会直接 panic —— 「搜索一下」把程序搞崩是最不该有的。
            let when: String = h.created.chars().take(16).collect();
            println!("{when}  [{}]  {}", h.label, h.path);
            println!("    {}", h.snippet);
        }
        println!("\n共 {} 条", hits.len());
        return Ok(());
    }

    // 从 `routes/` 全量重建知识库。

    //
    // 这是 ADR-0003 §7「L1 文档层可以从 L0 事实层全量重放」的可执行证明。
    // 三种场景都只有这一条出路：手滑删了 `kb/` 想重来、换了适配器要迁移、
    // 修好 bug 要补投之前失败的。**投递是幂等的，所以反复跑是安全的。**
    if args.iter().any(|a| a == "--replay-kb") {
        let store = store::Store::open(&data_root)?;
        let kb_root = cfg.kb_root(&data_root);
        println!("从 {} 重建 → {}", store.root().join("routes").display(), kb_root.display());
        let sink = kb::FileSink::new(store.root(), &kb_root);
        // 重放顺带更新索引——否则重建完 kb/ 还得再跑一次 --reindex，
        // 而「重建完搜不到」是最容易让人以为功能坏了的那种状态。
        let ix = index::Index::open(&data_root)
            .map_err(|e| log::error!("索引打不开，本次重放不更新索引: {e:#}"))
            .ok();
        let st = deliver::replay(&store, &sink, ix.as_ref())?;
        println!(
            "完成：投递 {} 条，跳过 {} 条（unknown / command 不进知识库），失败 {} 条",
            st.delivered, st.skipped, st.failed
        );
        // 有失败就用非零退出码，脚本里能判
        if st.failed > 0 {
            std::process::exit(1);
        }
        return Ok(());
    }

    // 给一段文字分类，输出一级标签。
    //
    // 存在的理由不只是排障：`spike/m2_bench.py` 的标签评测**必须走这条路**，
    // 否则它自带一份提示词和解析器，报出来的分数和产品实际行为对不上。
    // 那个坑真的踩过——基准报 18/18 而生产 17/18，差异稳定复现却查不出根因
    // （`docs/benchmarks-m2.md` §9）。评测和产品共用同一段代码，
    // 这类疑问从根上就不会出现。
    if args.iter().any(|a| a == "--classify") {
        let url = cfg.llm_url.as_deref().unwrap_or(correct::DEFAULT_URL);
        // 一次性命令**只探不拉**：边车冷启动要几十秒，为一句分类去拉起
        // 不合理。但必须探一次——门控读的是全局健康状态，
        // 而这条路径没有守护进程那套 ensure_available 去填它。
        sidecar::probe(url);
        let text = args_after(&args, "--classify")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--classify 后面要跟一段文字"))?
            .to_string();
        let r = label::Classifier::new(url).classify(&text);
        // 只输出类名，便于脚本消费；来源走 stderr，不污染 stdout
        println!("{}", r.label.as_str());
        eprintln!(
            "（来源：{}）",
            match r.source {
                label::Source::Explicit => "用户明说的显式标记",
                label::Source::Model => "模型推断",
            }
        );
        return Ok(());
    }

    // 环境自检，排查「按了没反应」
    if args.iter().any(|a| a == "--diagnose") {
        return diagnose(&vendor, &data_root);
    }

    // ------------------------------------------------------------------
    // 通话（M3 / ADR-0007）。
    //
    // 三个入口，都**不碰麦克风**：
    //   --ask <文字>       文字进 → 语音出（跳过 ASR）
    //   --say <文字>       只测 TTS 那一段
    //   --talk-turn <wav>  **完整一轮，且走的是守护进程那条代码路径**
    //                      （ASR → 会话状态机 → LLM → TTS → 播放）
    //
    // 为什么 `--talk-turn` 不是可有可无的：守护进程那一轮的入口是**录音键**，
    // 而按键、麦克风权限、TCC 这几样都没法在无人值守下复现。没有这个入口，
    // 「推键式链路真的通」就永远只能靠人肉按一次键来证明——
    // 而那正是这个仓库反复吃过亏的地方（`benchmarks-m3.md` §7.5：
    // 测量设计有缺陷时，数字算得再对也是假的）。
    // 它跑的是 `answer_out_loud` **同一个函数**，只是文字从 wav 来而不是从麦克风来。
    // ------------------------------------------------------------------
    if args.iter().any(|a| a == "--talk-turn") {
        let wav = args_after(&args, "--talk-turn")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--talk-turn 后面要跟一个 wav 路径"))?
            .to_string();
        let lang = match flag_value(&args, "--lang") {
            Some(v) => talk::TalkLang::parse(v)?,
            None => cfg.talk_lang,
        };
        // `--host fake`：附着到进程内的假宿主跑这一轮——推理经「宿主」、
        // 事件报给「宿主」，跑完把宿主收到的事件逐行打出来。
        // 这是 P2 用真实宿主跑 `--talk-turn --host a3` 之前的可测入口。
        let cli_host = attach_cli_host(&args)?;
        // 会话状态机要么已经开着，要么按这次的语言现开一个。
        // 命令行要能独立跑完整一轮，所以不能依赖 `talk_enabled`——
        // 那个开关管的是**守护进程**要不要在录音后自动接话。
        if with_session(|s| s.lang()).is_none() {
            open_session(lang);
        }
        // ⚠️ **这一步不能省：它等价于守护进程里「按下录音键」。**
        // 少了它，会话还停在 Idle，后面 finish_listening / turn_ready
        // 会被状态机当成非法转移全部拒掉——而拒绝只写 warning，
        // 于是日志里会出现「0 轮」这种自相矛盾的结果（实测踩到过）。
        if let Some(Err(e)) = with_session(|s| s.begin_turn()) {
            log::warn!("开不了一轮：{e}");
        }
        println!("== 通话一轮（离线，不走麦克风）==");
        // ASR：用上面已经构造好的 `asr`（同一个 Dispatch），**不要再按
        // `cfg.asr_backend` 重新 `engine::build` 一个**——PR #106 评审第 3 轮
        // Low 项：重新 build 会绕开升级空档里的 `pinned_backend` 退回逻辑，
        // 读到的是磁盘上原始的 `speech_swift`，这一轮会直接撞上还没装好的运行时。
        let asr_lang = if lang == talk::TalkLang::Th {
            asr::AsrLang::Thai
        } else {
            asr::AsrLang::Auto
        };
        // 分段耗时：命令行这一轮从「开始转写」起算（没有松键这一刻，也没有录音时长）。
        timings::begin_at(Instant::now(), "conversation", None, asr.name());
        let t_asr = Instant::now();
        let transcript = asr
            .transcribe(std::path::Path::new(&wav), asr_lang)
            .with_context(|| format!("转写失败：{wav}"))?;
        timings::mark(timings::Stage::AsrDone);
        let heard = paste::sanitize(&transcript.text);
        println!(
            "① 听到（ASR {:.2}s）：{heard}",
            t_asr.elapsed().as_secs_f32()
        );
        if heard.trim().is_empty() {
            // 空转写要**显式收尾**：会话那边会把这一轮当作「没人说话」丢掉，
            // 不留空轮次（`session.rs` 的用例钉住这条）。
            with_session(|s| s.finish_listening());
            with_session(|s| s.turn_ready("", None));
            println!("（这段音频没有语音，轮次结束）");
            timings::finish("empty");
            cli_host.finish();
            return Ok(());
        }
        // ②③④ 与守护进程一模一样：会话推进 → LLM → TTS → 播放
        let meta = TurnMeta {
            content_hash: None,
            asr_lang: transcript.lang.clone(),
        };
        answer_out_loud(&cfg, &heard, lang, Some(&meta));
        if let Some(t) = timings::last() {
            if let Some(line) = timings::menu_line(&t, cfg.ui_lang) {
                println!("⏱ {line}");
            }
        }
        cli_host.finish();
        return Ok(());
    }

    // ------------------------------------------------------------------
    //   --timings [--last N]   每轮分段耗时的统计（中位数 / p90 / 最大值）
    //
    // 数据来自 `<数据目录>/derived/timings.jsonl`（每轮一行，只有数字与枚举）。
    // 只报这三个数：仓库规矩是**不报一个好看的区间**。
    // ------------------------------------------------------------------
    if args.iter().any(|a| a == "--timings") {
        let path = data_root.join("derived").join("timings.jsonl");
        let last_n = match flag_value(&args, "--last") {
            Some(v) => Some(v.parse::<usize>().context("--last 后面要跟一个正整数")?),
            None => None,
        };
        let recs = timings::read_records(&path);
        if recs.is_empty() {
            println!("还没有分段耗时记录（{}）——跑一轮对话或输入法之后再看", path.display());
        } else {
            print!("{}", timings::report(&recs, last_n));
            print!("{}", input_timings::report(&recs, last_n));
            println!("
来源：{}", path.display());
        }
        return Ok(());
    }

    if args.iter().any(|a| a == "--ask") {
        let text = args_after(&args, "--ask")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--ask 后面要跟一句问话"))?
            .to_string();
        let lang = match flag_value(&args, "--lang") {
            Some(v) => talk::TalkLang::parse(v)?,
            None => cfg.talk_lang,
        };
        let engines = talk::Engines::from_config(&cfg);
        println!(
            "LLM {} @ {}\nTTS {} @ {}",
            engines.llm.name(),
            cfg.talk_llm_url.as_deref().unwrap_or(talk::DEFAULT_LLM_URL),
            engines.tts.name(),
            engines.tts.endpoint().unwrap_or("(内置)")
        );
        // **和守护进程同一条路**：边出边合成。`--no-stream` 强制走老的
        // 整句路径——它是 A/B 测量首字延迟的唯一开关，也是流式出问题时的
        // 退路（不用改配置、不用重编译）。
        if args.iter().any(|a| a == "--no-stream") {
            let reply = talk::answer(&engines, &cfg, &text, lang)?;
            println!("\n问：{text}\n答：{reply}\n");
            let played = talk::speak(&engines, &reply, lang)?;
            println!("（整句路径，已播放 {:.2}s）", played.as_secs_f32());
            return Ok(());
        }
        let (reply, played) =
            talk::answer_and_speak_streamed(&engines, &cfg, &text, lang, &mut || {})?;
        println!("\n问：{text}\n答：{reply}");
        println!("\n（流式路径，已播放 {:.2}s）", played.as_secs_f32());
        return Ok(());
    }

    // `--translate <文字> --to en|zh|th`：文字 → 翻译 → 打印，不上屏、不碰麦克风。
    // 和守护进程走同一个 `translate::translate`，用于无人值守验证翻译链路。
    if args.iter().any(|a| a == "--translate") {
        let text = args_after(&args, "--translate")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--translate 后面要跟一段文字"))?
            .to_string();
        let to = flag_value(&args, "--to")
            .ok_or_else(|| anyhow::anyhow!("--translate 需要 --to en|zh|th"))?;
        let target = translate::Target::parse(to)
            .ok_or_else(|| anyhow::anyhow!("--to 只认 en / zh / th，收到 {to:?}"))?;
        println!(
            "LLM @ {}（超时 {}s）",
            cfg.talk_llm_url.as_deref().unwrap_or(talk::DEFAULT_LLM_URL),
            translate::TRANSLATE_TIMEOUT_SECS
        );
        match translate::translate(&cfg, &text, target) {
            Ok(out) => {
                println!("\n原文：{text}\n译文（{}）：{out}", target.as_str());
                return Ok(());
            }
            Err(why) => {
                // 守护进程这时会把原文上屏；CLI 里如实报失败并以非零退出，方便脚本判断。
                println!("\n原文：{text}\n没有译文：{why}（守护进程此时会原文上屏）");
                std::process::exit(1);
            }
        }
    }

    // ---- 声纹 + 规则口令（防混淆，不是安全认证）----
    //
    // 一次验证 = 一段录音：ASR 转写 → 声纹分数 ≥ 阈值 → 规则口令（LLM 判）→
    // 防重放，都过才算过。CLI 自测一律配 AGENTEAR_DATA 指向临时目录。

    // `--voiceprint-fetch`：下载 CAM++ 声纹模型，打印路径与 sha。
    if args.iter().any(|a| a == "--voiceprint-fetch") {
        let p = voiceprint::model::fetch_blocking()?;
        println!("声纹模型已就绪：{}", p.display());
        println!(
            "sha256：{}（{} 字节）",
            voiceprint::model::MODEL_SHA256,
            voiceprint::model::MODEL_BYTES
        );
        return Ok(());
    }

    // 取某个 flag 之后、直到下一个 `--xxx` 之前的位置参数（wav 路径列表）。
    fn positional_after(args: &[String], flag: &str) -> Vec<String> {
        let Some(i) = args.iter().position(|a| a == flag) else {
            return Vec::new();
        };
        args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .cloned()
            .collect()
    }

    // 加载声纹模型做打分器；没装时返回 None（调用方用占位 scorer，verify 会先报 model_missing）。
    fn load_embedder() -> Result<Option<voiceprint::embed::Embedder>> {
        if !voiceprint::model::is_installed() {
            return Ok(None);
        }
        let p = voiceprint::model::model_path().context("数据目录未初始化")?;
        Ok(Some(voiceprint::embed::Embedder::load(&p)?))
    }

    // `--voiceprint-enroll a.wav b.wav c.wav …`：录入（≥3 段），打印每段与平均向量的余弦。
    if args.iter().any(|a| a == "--voiceprint-enroll") {
        let wavs = positional_after(&args, "--voiceprint-enroll");
        if wavs.len() < voiceprint::profile::MIN_SAMPLES {
            anyhow::bail!(
                "--voiceprint-enroll 至少要跟 {} 段 wav，收到 {} 段",
                voiceprint::profile::MIN_SAMPLES,
                wavs.len()
            );
        }
        let Some(embedder) = load_embedder()? else {
            anyhow::bail!("声纹模型没装，先跑 --voiceprint-fetch");
        };
        let mut samples = Vec::with_capacity(wavs.len());
        for w in &wavs {
            samples.push(voiceprint::wav::read_wav_16k(w)?);
        }
        let profile = voiceprint::profile::enroll(&embedder, &samples)?;
        for (i, s) in samples.iter().enumerate() {
            let e = embedder.embed(s)?;
            println!(
                "第 {} 段（{}）：与平均向量余弦 {:.4}",
                i + 1,
                wavs[i],
                voiceprint::embed::cosine(&e, &profile.embedding)
            );
        }
        voiceprint::profile::save(&data_root, &profile)?;
        println!(
            "已录入 {} 段，档案存到 {}（0600）",
            profile.samples,
            voiceprint::profile::path_of(&data_root).display()
        );
        return Ok(());
    }

    // `--voiceprint-rule "<规则>"`：写入配置；后面不跟值 = 只报告是否已设（不打印规则内容）。
    if args.iter().any(|a| a == "--voiceprint-rule") {
        let words = positional_after(&args, "--voiceprint-rule");
        if words.len() > 1 {
            // 没加引号时 shell 会把「木头做的物体 + 两位数字」拆成好几个参数，只存第一个就是半条规则
            anyhow::bail!("口令规则要用引号包成一个参数：--voiceprint-rule \"木头做的物体 + 两位数字\"");
        }
        match words.first().map(|v| v.trim()).filter(|v| !v.is_empty()) {
            Some(v) => {
                // 写坏的分段规则当场报出来（不打印规则内容）
                voiceprint::template::parse(v).context("口令规则写法不对")?;
                let v = v.to_string();
                // update 返回 false = 没落盘（磁盘满等）：旧规则还在生效，必须报错非零退出，
                // 不能打印「已写入」骗用户
                if !config::update(|c| c.voiceprint_rule = Some(v.clone())) {
                    anyhow::bail!("口令规则没写进配置（保存 config.json 失败），旧规则仍在生效");
                }
                println!(
                    "已写入口令规则（{} 个字）。内容不打印，要看就打开 config.json",
                    v.chars().count()
                );
            }
            None => {
                let set = config::get()
                    .voiceprint_rule
                    .as_deref()
                    .is_some_and(|r| !r.trim().is_empty());
                println!(
                    "口令规则：{}",
                    if set {
                        "已设置（内容不打印，打开 config.json 查看）"
                    } else {
                        "未设置——用 --voiceprint-rule \"<规则>\" 设置"
                    }
                );
            }
        }
        return Ok(());
    }

    // `--voiceprint-verify x.wav [--text "<转写>"]`：不给 --text 就走守护进程同一个
    // asr.transcribe 转写。打印转写、分数、结果；通过 exit 0，否则 exit 1。
    if args.iter().any(|a| a == "--voiceprint-verify") {
        let wav = flag_value(&args, "--voiceprint-verify")
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| anyhow::anyhow!("--voiceprint-verify 后面要跟 wav 路径"))?
            .to_string();
        let samples = voiceprint::wav::read_wav_16k(&wav)?;
        let transcript = if args.iter().any(|a| a == "--text") {
            flag_value(&args, "--text")
                .filter(|t| !t.starts_with("--"))
                .ok_or_else(|| anyhow::anyhow!("--text 后面要跟转写文字"))?
                .to_string()
        } else {
            asr.transcribe(std::path::Path::new(&wav), cfg.asr_lang)?.text
        };
        // 模型没装时 verify 会先报 model_missing，打分器用占位顶上
        let scorer: Box<dyn voiceprint::verify::VoiceScorer> = match load_embedder()? {
            Some(e) => Box::new(e),
            None => Box::new(voiceprint::verify::UnavailableScorer),
        };
        // mock 引擎没有判定模型：用 ErrorJudge 顶位，让 verify 走 judge_unavailable
        let judge: Box<dyn voiceprint::rule::RuleJudge> =
            match voiceprint::rule::LlmJudge::from_config(&cfg) {
                Ok(j) => Box::new(j),
                Err(e) => Box::new(voiceprint::rule::ErrorJudge(format!("{e:#}"))),
            };
        let outcome = voiceprint::verify::verify(
            &cfg,
            &data_root,
            scorer.as_ref(),
            judge.as_ref(),
            &samples,
            &transcript,
        );
        println!("转写：{transcript}");
        if let Some(s) = outcome.score() {
            println!("声纹分数：{s:.4}（阈值 {:.2}）", cfg.voiceprint_threshold);
        }
        println!("结果：{}（{}）", outcome.reason_code(), outcome.user_message());
        // 命令行是本人在自己机器上调试，把判定理由 / 错误原因也打出来（守护进程不念这些）
        match &outcome {
            voiceprint::verify::Outcome::RuleFailed { why, .. } => println!("判定理由：{why}"),
            voiceprint::verify::Outcome::JudgeUnavailable { err, .. } => println!("判定失败原因：{err}"),
            _ => {}
        }
        if outcome.passed() {
            return Ok(());
        }
        std::process::exit(1);
    }

    // `--voiceprint-score a.wav b.wav`：只打印两段的声纹余弦（调试用）。
    if args.iter().any(|a| a == "--voiceprint-score") {
        let wavs = positional_after(&args, "--voiceprint-score");
        if wavs.len() != 2 {
            anyhow::bail!("--voiceprint-score 要跟两个 wav 路径，收到 {}", wavs.len());
        }
        let Some(embedder) = load_embedder()? else {
            anyhow::bail!("声纹模型没装，先跑 --voiceprint-fetch");
        };
        let a = embedder.embed(&voiceprint::wav::read_wav_16k(&wavs[0])?)?;
        let b = embedder.embed(&voiceprint::wav::read_wav_16k(&wavs[1])?)?;
        println!(
            "cos({} , {}) = {:.6}",
            wavs[0],
            wavs[1],
            voiceprint::embed::cosine(&a, &b)
        );
        return Ok(());
    }

    // `--fetch-melo`：下载安装播报引擎 MeloTTS，然后合成一句冒烟（**只合成，不播放**）。
    if args.iter().any(|a| a == "--fetch-melo") {
        if melo::installed() {
            println!("✅ MeloTTS 已安装（{}）", melo::install_dir().map(|d| d.display().to_string()).unwrap_or_default());
        } else {
            println!(
                "下载 MeloTTS（运行时 {:.0} MB + 模型 {:.0} MB）…",
                melo::RUNTIME.bytes as f64 / 1e6,
                melo::MODEL.bytes as f64 / 1e6
            );
            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let d2 = done.clone();
            let progress = std::thread::spawn(move || {
                while !d2.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Some((a, b)) = melo::progress_bytes() {
                        if b > 0 {
                            eprint!("\r  {:>5.1}%  {:.0} / {:.0} MB   ", a as f64 * 100.0 / b as f64, a as f64 / 1e6, b as f64 / 1e6);
                        }
                    } else if matches!(melo::state(), download::State::Verifying) {
                        eprint!("\r  校验通过，解包中……                ");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            });
            let t0 = Instant::now();
            let r = melo::install_blocking();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = progress.join();
            eprintln!();
            let dir = r?;
            println!("✅ MeloTTS 已安装到 {}（{:.0}s）", dir.display(), t0.elapsed().as_secs_f64());
        }
        let tts = melo::MeloTts::installed().context("MeloTTS 安装后仍找不到关键文件")?;
        let t0 = Instant::now();
        let wav = talk::TtsEngine::synthesize(&tts, "你好，这是 AgentEar 的播报测试。Daily briefing is ready.", talk::TalkLang::Zh)?;
        // 16-bit 单声道：时长 = 数据字节 / (采样率 × 2)
        let rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]).max(1);
        println!(
            "冒烟合成 {:.2}s，{} 字节，约 {:.2}s 音频（{rate} Hz）",
            t0.elapsed().as_secs_f32(),
            wav.len(),
            (wav.len().saturating_sub(44)) as f64 / (rate as f64 * 2.0)
        );
        return Ok(());
    }

    // `--briefing-say <文字>`：走与宿主 speak **同一个**播放器（`host::default_player`），
    // 按 `briefing_tts_engine` 选引擎，真合成、真播放。冒烟用。
    if args.iter().any(|a| a == "--briefing-say") {
        let text = args_after(&args, "--briefing-say")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--briefing-say 后面要跟一段文字"))?
            .to_string();
        let lang = match flag_value(&args, "--lang") {
            Some(v) => talk::TalkLang::parse(v)?,
            None => talk::TalkLang::Zh,
        };
        let cmd = host::SpeakCmd {
            command_id: "cli-briefing-say".into(),
            text: text.clone(),
            lang: match lang {
                talk::TalkLang::Zh => "zh-CN",
                talk::TalkLang::En => "en-US",
                talk::TalkLang::Th => "th-TH",
            }
            .into(),
            voice: None,
            style: None,
            tone: None,
            rate: None,
        };
        let route = host::briefing_route(cfg.briefing_tts_engine, melo::installed(), lang);
        let t0 = Instant::now();
        let outcome = host::default_player()(&cmd, &mut || {});
        println!("播报（{route:?}）{outcome:?}，{:.2}s：{text}", t0.elapsed().as_secs_f32());
        if route == host::BriefingRoute::VoxcpmFetchMelo {
            // 播放器在后台开始了下载；命令行马上要退出，别留下孤儿 curl（.part 保留，下次续传）。
            melo::cancel();
            download::kill_curls();
            println!("MeloTTS 还没装：这次用了 VoxCPM2。用 agentear --fetch-melo 安装");
        }
        return match outcome {
            host::PlayOutcome::Failed(r) => Err(anyhow::anyhow!("播报失败：{r}")),
            _ => Ok(()),
        };
    }

    if args.iter().any(|a| a == "--say") {
        let text = args_after(&args, "--say")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--say 后面要跟一段文字"))?
            .to_string();
        let lang = match flag_value(&args, "--lang") {
            Some(v) => talk::TalkLang::parse(v)?,
            None => cfg.talk_lang,
        };
        let engines = talk::Engines::from_config(&cfg);
        let played = talk::speak(&engines, &text, lang)?;
        println!(
            "TTS {} 说了 {:.2}s：{text}",
            engines.tts.name(),
            played.as_secs_f32()
        );
        return Ok(());
    }

    // ---- 录音提示音：试听 / 导出波形 ----
    //
    // `--cue <名字>` 直接播一声（不看 `record_cue` 开关，方便关着时也能试听）；
    // `--cue-wav <名字> <out.wav> [--rate 16000]` 把**守护进程播的同一段波形**
    // 写成文件——`scripts/cue-asr-check.py` 拿它混进录音，实测 ASR 会不会被它带偏。
    // 名字：start / start-conversation / upgrade / end / end-conversation。
    if args.iter().any(|a| a == "--cue" || a == "--cue-wav") {
        let wav_mode = args.iter().any(|a| a == "--cue-wav");
        let flag = if wav_mode { "--cue-wav" } else { "--cue" };
        let rest = args_after(&args, flag);
        let name = rest.first().copied().unwrap_or("");
        let c = cue::Cue::from_name(name).ok_or_else(|| {
            let names: Vec<_> = cue::Cue::ALL.iter().map(|c| c.name()).collect();
            anyhow::anyhow!("{flag} 要跟一个名字：{}", names.join(" / "))
        })?;
        if wav_mode {
            let out = rest.get(1).copied().ok_or_else(|| anyhow::anyhow!("--cue-wav 还要一个输出路径"))?;
            let rate: u32 = match flag_value(&args, "--rate") {
                Some(v) => v.parse().context("--rate 要是整数")?,
                None => 16_000,
            };
            std::fs::write(out, cue::wav_bytes(c, rate)).with_context(|| format!("写 {out} 失败"))?;
            println!("{}：{}ms @ {rate} Hz → {out}", c.name(), c.duration_ms());
        } else {
            // `--repeat N`：同一进程里连播 N 次，量「复用」路径的延迟——
            // 守护进程里除了第一声，走的都是这条。
            let n: u32 = match flag_value(&args, "--repeat") {
                Some(v) => v.parse().context("--repeat 要是整数")?,
                None => 1,
            };
            // `--gap-ms`：两次之间等多久。量「闲置一阵之后再按」是不是又变慢。
            let gap: u64 = match flag_value(&args, "--gap-ms") {
                Some(v) => v.parse().context("--gap-ms 要是整数")?,
                None => 300,
            };
            for _ in 0..n.max(1) {
                cue::play(c);
                // 播放在专用线程上是异步的；进程退出会把它一起带走，所以等它播完。
                std::thread::sleep(Duration::from_millis(c.duration_ms() as u64 + gap));
            }
            println!("{}（{}ms）×{}", c.name(), c.duration_ms(), n.max(1));
        }
        return Ok(());
    }

    // ---- 语音指令表：列 / 加 / 用录音加 ----
    //
    // 「录一条语音定义指令」的落点：**录的那句话先过 ASR 变成触发短语**，
    // 再写进 `commands.json`。⚠️ ASR 会听错，所以文件必须可编辑
    // （菜单里也有「打开指令表」），否则用户会得到一条永远匹配不上的指令。
    if args.iter().any(|a| a == "--commands") {
        let dir = data_root.clone();
        for c in commands::load(&dir)? {
            println!(
                "{:<16} → {:?}   别名: {}",
                c.phrase,
                c.action,
                if c.aliases.is_empty() { "（无）".into() } else { c.aliases.join(" / ") }
            );
        }
        println!("\n文件: {}", commands::path_in(&dir).display());
        return Ok(());
    }

    if args.iter().any(|a| a == "--add-command") || args.iter().any(|a| a == "--add-command-wav") {
        let dir = data_root.clone();
        let from_wav = args.iter().any(|a| a == "--add-command-wav");
        let flag = if from_wav { "--add-command-wav" } else { "--add-command" };
        let raw = args_after(&args, flag)
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("{flag} 后面要跟{}", if from_wav { "一个 wav 路径" } else { "一句短语" }))?
            .to_string();
        let phrase = if from_wav {
            // 要显式给语言：中英走 SenseVoice 默认路径，泰语要指明（同 --transcribe 的规矩）
            let lang = match flag_value(&args, "--lang") {
                Some("th") => asr::AsrLang::Thai,
                _ => asr::AsrLang::Auto,
            };
            // 用上面已经构造好的 `asr`（同一个 Dispatch），不要按
            // `config::get().asr_backend` 重新 build——PR #106 评审第 3 轮
            // Low 项，理由同 `--talk-turn` 那处。
            let t = asr.transcribe(std::path::Path::new(&raw), lang)?;
            let text = paste::sanitize(&t.text);
            println!("听到: {text}");
            text
        } else {
            raw
        };
        let action = match flag_value(&args, "--action").unwrap_or("builtin") {
            "builtin" => commands::Action::Builtin {
                name: flag_value(&args, "--name").unwrap_or("note").to_string(),
                value: flag_value(&args, "--value").map(str::to_string),
            },
            "open_url" => commands::Action::OpenUrl {
                url: flag_value(&args, "--url")
                    .ok_or_else(|| anyhow::anyhow!("open_url 需要 --url"))?
                    .to_string(),
            },
            "http_post" => commands::Action::HttpPost {
                url: flag_value(&args, "--url")
                    .ok_or_else(|| anyhow::anyhow!("http_post 需要 --url"))?
                    .to_string(),
                body: flag_value(&args, "--body").unwrap_or("").to_string(),
            },
            other => anyhow::bail!("--action 只认 builtin / open_url / http_post，收到 {other:?}"),
        };
        let cmd = commands::Command {
            phrase: phrase.clone(),
            aliases: Vec::new(),
            action,
            note: None,
            // `--add-command --confirm` 可以给「本来不用问」的动作加一道确认
            confirm: args.iter().any(|a| a == "--confirm"),
        };
        cmd.validate().context("这条指令不合法")?;
        let mut all = commands::load(&dir)?;
        if all.iter().any(|c| commands::normalize(&c.phrase) == commands::normalize(&phrase)) {
            println!("⚠️ 「{phrase}」已经存在，先删掉再加（指令表文件: {}）", commands::path_in(&dir).display());
            return Ok(());
        }
        all.push(cmd);
        commands::save(&dir, &all)?;
        println!("✅ 已加指令「{phrase}」→ {} 条，文件: {}", all.len(), commands::path_in(&dir).display());
        if from_wav {
            println!("   ⚠️ 短语是 ASR 听出来的，**听错了就打开那个文件改**（菜单里也有「打开指令表」）");
        }
        return Ok(());
    }

    // ---- 语音指令表：**走一遍完整流程**（含二次确认）----
    //
    // 和内建那条路用的是**同一个函数**（`run_command_turn`），所以它不是
    // 「模拟」：它就是守护进程按一次录音键之后跑的东西。
    // 加它的理由是这一层的性质——**确认逻辑错了就会把东西发出去**，
    // 而「对着麦克风按键 + 说话」没法无人值守复现。
    //
    //   agentear --run-command "记到 notion 明天要测 AEC"
    //     → 打印要确认什么，**不执行**
    //   agentear --run-command "记到 notion 明天要测 AEC" --reply "确认"
    //     → 第一轮问，第二轮答，然后才执行
    if args.iter().any(|a| a == "--run-command") {
        let text = args_after(&args, "--run-command")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--run-command 后面要跟一句话"))?
            .to_string();
        let hash = format!("dryrun-{}", std::process::id());
        // CLI 路径上还没有 store（守护进程那条在 636 行才建），这里自己开一个：
        // 只用来读指令表，不写任何东西。
        let store = store::Store::open(&data_root)?;
        // `--host fake`：附着到进程内假宿主——验「附着时只提出、确认归宿主」这条规则。
        // 跑完把宿主收到的事件打出来。
        let fake_host = attach_cli_host(&args)?;
        let done = |h: &CliHost| h.finish();
        println!("① 用户说：{text}");
        let first = run_command_turn(&store, &cfg, &text, &hash);
        match first {
            CommandTurn::NotMine => {
                println!("   → 没命中指令表（正常路径会走对话）");
                done(&fake_host);
                return Ok(());
            }
            CommandTurn::Handled => {
                println!("   → 已处理（这个动作不需要二次确认）");
                done(&fake_host);
                return Ok(());
            }
            CommandTurn::Asked => println!("   → 等确认，**什么都没执行**"),
        }
        let reply = args_after(&args, "--reply").first().copied();
        let Some(reply) = reply else {
            println!("\n（要接着测确认，加 --reply \"确认\" / --reply \"取消\"）");
            // 进程要退出了，把待确认丢掉，别留下一个「挂着」的假状态
            drop_pending("命令行干跑结束");
            done(&fake_host);
            return Ok(());
        };
        println!("\n② 用户回答：{reply}");
        let verdict = commands::classify_confirmation(reply);
        println!("   → 判定：{verdict:?}");
        let outcome = run_command_turn(&store, &cfg, reply, &hash);
        match outcome {
            CommandTurn::Handled => println!("   → 处理完毕"),
            CommandTurn::Asked => println!("   → 又要确认一次（回答里又命中了一条向外指令）"),
            CommandTurn::NotMine => println!("   → 待确认已作废，这一轮按普通输入处理"),
        }
        drop_pending("命令行干跑结束");
        done(&fake_host);
        return Ok(());
    }

    // ---- Agent24 配对诊断（无人值守验收用，不起守护进程、不碰按键）----
    //
    // `--agent24-pair`：跑一遍和设置里「连接 Agent24」**同一个** `a3_pair::pair`。
    // `--agent24-startup`：只跑一遍守护进程启动时的判定与迁移（`a3_pair::run_startup`），
    // 不起连接守护线程——用来验证「从钥匙串时代升级上来 → 自动重新签发写 token 文件」。
    if args.iter().any(|a| a == "--agent24-pair") {
        return match a3_pair::pair(&data_root) {
            Ok(()) => {
                println!("已配对；token 在 {}", a3_pair::token_path(&data_root).display());
                Ok(())
            }
            Err(e) => anyhow::bail!("配对失败：{e:?}"),
        };
    }
    if args.iter().any(|a| a == "--agent24-startup") {
        let (plan, st) = a3_pair::run_startup(&data_root);
        println!("启动计划：{plan:?}；设置状态：{st:?}");
        println!("token 文件：{:?}", a3_pair::load_token(&data_root));
        return Ok(());
    }

    // ---- 语音指令表：**干跑**（只报命中，不执行）----
    //
    // 两个用处：① 用户改完 `commands.json` 可以先干跑一遍再上嘴；
    // ② 我自己验收匹配器——**不必真的发一条录音、也不必真的发一次邮件**。
    // 刻意**不执行**任何动作：这个入口的全部价值就是「可看不可做」。
    if args.iter().any(|a| a == "--match-command") {
        let dir = data_root.clone();
        let text = args_after(&args, "--match-command")
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("--match-command 后面要跟一句话"))?
            .to_string();
        let all = commands::load(&dir)?;
        // ---- 给宿主程序（Agent24）的机器可读输出 ----
        //
        // ⚠️ **这是 AgentEar 与外壳之间冻结的那条边界**（见 ADR-0008）：
        // AgentEar 只**提出**一个动作，**执行由宿主做**。
        // 所以这里**绝不执行**任何东西，只把「命中了什么、要不要确认、
        // 对象是谁」结构化交出去。
        //
        // 为什么是「提出」而不是「执行」：确认界面、执行、回执展示、凭据管理
        // 全在宿主那一侧（jason 2026-09-15 拍板）——AgentEar 是推键式一问一答，
        // 没有界面，也**已经停止**在这条线上继续开发。
        if args.iter().any(|a| a == "--json") {
            let payload = proposal_json(&all, &text, &dir);
            println!("{}", serde_json::to_string_pretty(&payload)?);
            return Ok(());
        }
        println!("原文:     {text}");
        println!("归一后:   {}", commands::normalize(&text));
        match commands::match_text(&all, &text) {
            None => {
                println!("命中:     （无）→ 走 LLM 兜底，当作一次普通对话");
                println!("\n指令表 {} 条，文件: {}", all.len(), commands::path_in(&dir).display());
            }
            Some(hit) => {
                println!("命中短语: {}", hit.phrase);
                println!("剩下的:   {:?}", hit.rest);
                println!("动作:     {:?}", hit.action);
                let opt_in = all
                    .iter()
                    .find(|c| c.phrase == hit.phrase)
                    .map(|c| c.confirm)
                    .unwrap_or(false);
                if commands::needs_confirm(&hit.action, opt_in) {
                    println!("二次确认: **要**（向外动作，执行前会先问一句）");
                    println!("问句:     {}", commands::confirm_prompt(&hit.action, &hit.rest, &text));
                } else {
                    println!("二次确认: 不要（本机动作 / 只打开网页）");
                }
                println!("（干跑：**没有执行**任何动作）");
            }
        }
        return Ok(());
    }

    // 打印每一个修饰键事件，确认按键到底有没有被收到
    if args.iter().any(|a| a == "--debug-keys") {
        hotkey::set_debug_keys(true);
        log::info!("已开启按键调试：将打印每一个 flagsChanged 事件");
    }

    let store = store::Store::open(&data_root)?;
    log::info!("数据目录: {}", store.root().display());
    tray::set_data_root(data_root.clone());
    log::debug!("配置: {:?}", config_for_log(&cfg));

    // 启动时清一次过期 raw。之后由工作线程每 6 小时再查一次——守护进程
    // 一开就是几周，只在启动时清等于对常开的机器不生效。
    if let Err(e) = store.purge_older_than(cfg.retention_days) {
        log::error!("清理过期 raw 音频失败: {e:#}");
    }

    // 上次没投成的，这次启动补上（ADR-0003 §4.2）。
    //
    // 放在这里而不是工作线程里：补投只读写本地文件，几毫秒的事，
    // 而放到线程里会和第一次录音抢同一批 route 文件。
    if cfg.kb_enabled {
        let sink = kb::FileSink::new(store.root(), cfg.kb_root(&data_root));
        if let Err(e) = sink.health() {
            log::error!("知识库目录不可用，本次运行只写 routes/: {e:#}");
        } else {
            let ix = index::Index::open(&data_root).ok();
            deliver::drain(&store, &sink, ix.as_ref());
        }
    }

    // 权限引导：想用右 Command 就必须有辅助功能权限。
    // 用 log:: 而非 println!，因为从 Finder 启动 .app 时 stdout 无处可去。
    if cfg.trigger == config::Trigger::RightCommand && !hotkey::is_accessibility_trusted() {
        log::warn!("未获得「辅助功能」权限，无法监听单独的右 Command 键");
        log::warn!("  正在弹出系统授权对话框——授权后**必须重启本程序**才生效");
        log::warn!("  路径：系统设置 → 隐私与安全性 → 辅助功能");
        log::warn!("  注意：.app 的权限与终端是分开的，各自要授权一次");
        hotkey::prompt_accessibility();
    }

    let mut listener = hotkey::Listener::start(cfg.trigger)?;

    // 自动上屏。配置里的开关优先，`--no-auto-paste` / AGENTEAR_AUTO_PASTE=0
    // 作为一次性覆盖（不写回配置，重启即恢复菜单里的设置）。
    //
    // 同样吃辅助功能权限：CGEventPost 未授权时**静默失败**——不报错、什么也
    // 不发生。所以这里主动降级，不然用户会看到「转写成功但没上屏」且日志无痕。
    let want_paste = cfg.auto_paste
        && !args.iter().any(|a| a == "--no-auto-paste")
        && !matches!(
            std::env::var("AGENTEAR_AUTO_PASTE").as_deref(),
            Ok("0") | Ok("false") | Ok("no")
        );
    let can_paste = want_paste && hotkey::is_accessibility_trusted();
    if want_paste && !can_paste {
        log::warn!("自动上屏需要辅助功能权限，未授予 → 只写剪贴板，请手动 ⌘V");
    }
    paste::set_enabled(can_paste);

    // 通话形态：只有显式打开时才建会话，并在启动时把「用哪个语言」定下来。
    // 之后用户在菜单里改 `talk_lang` 会在**下一轮**生效（生效点是每轮
    // `answer_out_loud` 重新读配置的那一刻），不需要重启——
    // 这正是 jason 要的「过程中可以随时切」。
    log::info!(
        "模式：{}（talk_mode = {}）",
        match cfg.talk_mode {
            config::TalkMode::InputMethod => "输入法（按一下键 → 转写 → 上屏，不出声）",
            config::TalkMode::Conversation => "对话（按一下键 → 转写 → 上屏 → 把回答念出来）",
        },
        cfg.talk_mode.as_str()
    );
    if cfg.talk_mode == config::TalkMode::Conversation {
        open_session(cfg.talk_lang);
        // **连接优先、拉起兜底**（ADR-0002 §8）。异步做：就绪等待最长 90 秒，
        // 卡在启动路径上等于菜单栏一分半不出来。
        talk::ensure_sidecars_async(&cfg);
        let engines = talk::Engines::from_config(&cfg);
        log::info!(
            "对话模式：LLM {} @ {}，TTS {} @ {}，语言 {}",
            engines.llm.name(),
            cfg.talk_llm_url.as_deref().unwrap_or(talk::DEFAULT_LLM_URL),
            engines.tts.name(),
            engines.tts.endpoint().unwrap_or("(内置)"),
            cfg.talk_lang.as_str()
        );
        if cfg.talk_llm_engine == "mock" {
            log::warn!("对话用的是 mock 引擎：回答是本地写死的，不是模型产出");
        }
    } else if let Some(t) = cfg.input_translate.target() {
        // 输入法模式 + 开着翻译：只确保 LLM 边车（后台线程，不卡启动）。
        log::info!("输入法输出：翻译成 {}（input_translate = {}）", t.as_str(), cfg.input_translate.as_str());
        talk::ensure_llm_async(&cfg);
    }
    // 方言改写用的 Ornith 9B：选着方言就后台拉起（或校验 / 下载）；没选也跑一次，
    // 把上次强退留下的孤儿进程（pid 文件 + 命令行核对）收掉。
    dialect_llm::reconcile_async();

    println!("\n╭─────────────────────────────────────────────╮");
    println!("│  AgentEar M1 已就绪                          │");
    println!("╰─────────────────────────────────────────────╯");
    println!("  触发键：{}（按一下开始，再按一下停止）", listener.describe());
    println!(
        "  上屏：  {}",
        if can_paste {
            "自动粘贴到当前窗口（不会替你按回车）"
        } else {
            "仅写剪贴板，手动 ⌘V"
        }
    );
    println!("  数据：  {}", store.root().display());
    println!(
        "  留档：  {}",
        match cfg.retention_days {
            0 => "原始音频永久保留".to_string(),
            d => format!("原始音频保留 {d} 天，过期自动清理"),
        }
    );
    println!("  设置：  菜单栏图标 → 触发键 / 输入设备 / 自动上屏 / 保留期");
    println!("  退出：  菜单栏「退出 AgentEar」或 Ctrl+C\n");

    // macOS 的关键约束：Carbon 快捷键和 NSEvent 全局监听都靠 CFRunLoop 派发事件。
    // 主线程必须跑 run loop，否则事件注册成功但永远送不到——这正是最初
    // 「按 Ctrl+Shift+R 毫无反应」的原因。
    // 所以：状态机放工作线程，主线程只负责 run loop。
    let rx = listener.take_receiver();
    // 提示音线程先起、波形先构造好——否则开机后第一下提示音会晚约 100ms。
    // 开关关着也照样预热：代价是一条空闲线程 + 几十 KB，换来设置里
    // 随时打开都立刻跟手。
    cue::warm_up();
    std::thread::spawn(move || {
        if let Err(e) = worker(rx, store, asr) {
            log::error!("工作线程退出: {e:#}");
            // 这条路径也要收拾边车，否则它会活过 AgentEar。
            // T3.5.9 方案 B-lite 顺手补的：Qwen3-ASR 常驻服务（如果开着）同理——
            // 这条路径绕过了正常的 Drop（`std::process::exit` 之前没人调
            // `qwen3::stop_server`），孤儿此前只能靠下次启动的
            // `reap_stale_server` 按 pid 文件事后收，这里改成当场收。
            sidecar::shutdown();
            talk::shutdown_spawned();
            qwen3::stop_server("工作线程异常退出");
            std::process::exit(1);
        }
    });

    // 让 Ctrl+C / SIGTERM 也能收拾边车。**必须在拉起之前注册**，
    // 否则启动过程中收到信号会留下孤儿。
    sidecar::install_signal_handlers();

    // 开机自动启动：每次启动都对一次账，不是只在用户点开关时才处理——
    // 升级换了 .app 安装路径、或者用户手改了 config.json，都要在这里收敛
    // 到"配置说的" == "磁盘上 plist 里写的"。放后台线程：文件 I/O 没有
    // 理由挡住菜单栏图标出现。`apply()` 自己现读配置、自己持锁，
    // 这里不用传参数。
    std::thread::spawn(launch_agent::apply);

    // 自更新：清上次更新留下的残留，并在约 30 s 后开始定时查新版本（只提示，不自动装）。
    #[cfg(not(feature = "app-store"))]
    {
        update::set_data_root(data_root.clone());
        update::start_daemon();
    }

    // Agent24 附着（T6.1.2）：配对过就起连接守护（后台线程，连不上按 §5.6 退避）；
    // 没配对就什么都不做——独立版零行为变化。
    a3_pair::start(data_root.clone());

    // 边车按需拉起。**放后台线程**：拉起要等模型加载（实测冷启动几十秒），
    // 卡在这里会让菜单栏图标迟迟不出现，用户以为程序没启动。
    //
    // 只在纠错开着时才管它——关着的话连探测都省了。
    if cfg.correct_terms {
        let url = cfg.llm_url.clone().unwrap_or_else(|| correct::DEFAULT_URL.to_string());
        let autostart = cfg.llm_autostart;
        let command = cfg.llm_start_command.clone();
        std::thread::spawn(move || {
            if sidecar::ensure_available(&url, autostart, &command) {
                log::info!("边车可用：{url}");
            } else {
                log::warn!("边车不可用，术语纠错和标签识别会降级（文字照常上屏）");
            }
        });
    }

    // 菜单栏必须在主线程装，且要在 NSApplication::run() 之前
    let mtm = objc2::MainThreadMarker::new().expect("install 必须在主线程");
    // 上一次（崩溃 / kill -9）留下的孤儿常驻服务先收掉，再决定要不要起新的。
    qwen3::reap_stale_server();
    // 选着 Qwen3 且开了常驻：启动时就在后台把服务起好、模型加载好，
    // 别让开机后的第一句话去付那 1.6 s。
    {
        let c = config::get();
        if c.asr_backend == engine::AsrBackend::SpeechSwift
            && c.qwen3_resident
            && qwen3::is_ready(c.qwen3_model)
        {
            qwen3::warm_async(c.qwen3_model);
        }
    }
    // 守护进程才在内存回收后预热新的常驻服务（一次性命令马上退出，不需要）
    qwen3::enable_rewarm();
    let _tray = tray::install(mtm);
    log::debug!("菜单栏图标已安装");

    log::debug!("主线程进入 AppKit 事件循环……");
    tray::run(mtm)
}

/// `--check-update`：查一次、打印结果。查到了（不管有没有新版）exit 0，查不到 exit 1。
fn check_update_cli() -> i32 {
    #[cfg(feature = "app-store")]
    {
        println!("App Store 版由 App Store 管理更新");
        0
    }
    #[cfg(not(feature = "app-store"))]
    {
        let cur = update::current_version();
        println!("当前版本 v{cur}");
        let r = update::fetch_latest_json().and_then(|j| update::parse_release(&j, cur));
        match r {
            Ok(update::Check::UpToDate { latest }) => println!("已是最新（GitHub 最新 release：{latest}）"),
            Ok(update::Check::Newer(rel)) => {
                println!("有新版本 v{}", rel.version);
                match &rel.asset {
                    Ok(a) => println!("  安装包 {}（{:.0} MB，sha256 {}…）", a.name, a.bytes as f64 / 1e6, &a.sha256[..12]),
                    Err(e) => println!("  ⚠️ 没有可校验的安装包：{e}"),
                }
                match update::current_capability() {
                    update::Capability::Possible(app) => {
                        println!("  可就地更新 {}：从菜单栏「更新到 v{}」安装", app.display(), rel.version)
                    }
                    other => println!("  不能就地更新（{other:?}）：到 {} 下载", update::RELEASES_PAGE),
                }
            }
            Err(e) => {
                println!("查不到：{e}");
                return 1;
            }
        }
        0
    }
}

/// 启动日志里打印的那份配置：口令规则只说设没设，不打印内容（#164 评审 N2）。
fn config_for_log(cfg: &config::Config) -> config::Config {
    let mut c = cfg.clone();
    if c.voiceprint_rule.is_some() {
        c.voiceprint_rule = Some("<已设置，不打印>".into());
    }
    c
}

/// 给启动时抢救的录音补转写。失败只记日志：raw 已落盘，可用
/// `agentear --transcribe <raw/audio/<hash>.wav>` 手动重跑。
fn transcribe_recovered(store: &store::Store, asr: &dyn engine::AsrEngine, r: &store::Recovered) {
    let hash = &r.committed.content_hash;
    log::info!("给抢救的录音 {hash} 补转写（{:.1} 秒）", r.secs);
    match asr.transcribe(&r.committed.path, config::get().asr_lang) {
        Ok(t) if !t.text.trim().is_empty() => {
            match store.write_transcript(hash, &paste::sanitize(&t.text)) {
                Ok(p) => log::info!("抢救录音的转写已存 {}", p.display()),
                Err(e) => log::error!("写抢救录音的转写失败: {e:#}"),
            }
        }
        Ok(_) => log::warn!("抢救的录音 {hash} 转写为空"),
        Err(e) => log::error!(
            "抢救的录音 {hash} 转写失败（raw 已保存，可手动 --transcribe {}）: {e:#}",
            r.committed.path.display()
        ),
    }
}

fn worker(
    rx: std::sync::mpsc::Receiver<hotkey::Signal>,
    store: store::Store,
    // 收 trait 对象而不是具体类型：后端是运行时按配置选的，
    // 这个函数不该知道自己在跑哪一个。
    asr: Box<dyn engine::AsrEngine>,
) -> Result<()> {
    let mut state = State::Idle;
    let mut last_heartbeat = Instant::now();
    let mut last_purge = Instant::now();
    /// 过期 raw 的复查间隔。守护进程一开就是几周，只在启动时清等于对
    /// 常开的机器永远不生效。
    const PURGE_EVERY: Duration = Duration::from_secs(6 * 3600);

    // 启动时从 raw/.tmp 抢救出来的上次中断的录音：raw 已经提交，这里只补转写。
    let mut recovered = store.take_recovered();
    // 上一段自动录音结束（处理完）的时刻：紧跟着到的按键当「停」吃掉（`route_key`）。
    let mut auto_stopped_at: Option<Instant> = None;

    loop {
        // 空闲时一次补一条（只落 derived 转写：不上屏、不进剪贴板、不入知识库、不出声）。
        // 放在空闲分支里而不是启动路径上：转写可能要几秒，不能挡住热键。
        if matches!(state, State::Idle) {
            if let Some(r) = recovered.pop() {
                transcribe_recovered(&store, asr.as_ref(), &r);
                continue;
            }
        }
        // 录音期间不做清理：删文件的 IO 会和写 WAV 抢盘,
        // 而这条循环每 20ms 就要把采样搬进 session 一次
        if matches!(state, State::Idle) && last_purge.elapsed() >= PURGE_EVERY {
            last_purge = Instant::now();
            // 每次都重读配置，菜单里改了保留期不用重启
            if let Err(e) = store.purge_older_than(config::get().retention_days) {
                log::error!("清理过期 raw 音频失败: {e:#}");
            }
        }

        // 录音期间持续把采样搬进 session，避免 channel 无限堆积
        if let State::Recording {
            session, recorder, auto, ..
        } = &mut state
        {
            let pcm = recorder.drain();
            if !pcm.is_empty() {
                session.write(&pcm)?;
            }
            // 自动开的麦：端点检测说停就停（说完 / 没开口 / 到上限）
            if let Some(a) = auto.as_mut() {
                if let voiceprint::automic::Verdict::Stop(r) = a.ep.push(&pcm) {
                    log::info!("自动录音结束（{r:?}，有效语音 {:.1}s）", a.ep.speech_secs());
                    state = finish(state, &store, asr.as_ref(), Some(r))?;
                    // 从处理完这一刻起算：处理期间按下、排在通道里的键也会被当成「停」吃掉
                    auto_stopped_at = Some(Instant::now());
                    continue;
                }
            }
            // 每秒报一次时长，让「正在录」这件事可见
            tray::set_secs(session.duration_secs() as u32);
            if last_heartbeat.elapsed() >= Duration::from_secs(1) {
                log::info!("● 录音中 {:.0}s", session.duration_secs());
                last_heartbeat = Instant::now();
            }
            let limit = config::get().record_limit_secs as f32;
            if session.duration_secs() > limit {
                log::warn!(
                    "录音超过 {:.0} 秒上限，自动停止（设置里的录音上限，默认 {:.0} 秒）",
                    limit, asr::MAX_SEGMENT_SECS
                );
                state = finish(state, &store, asr.as_ref(), None)?;
                continue;
            }
        }

        if let Ok(signal) = rx.try_recv() {
            let recording = matches!(state, State::Recording { .. });
            let auto_recording = matches!(state, State::Recording { auto: Some(_), .. });
            // **手势 → 动作** 的判定在 `hotkey::intent` 里（纯函数、有真值表），
            // 这里只负责执行。放那边是因为「双击写成两次单击」这种错
            // 只有真按键能暴露，而真按键在单测里造不出来。
            // 自动开的麦里任何一下按键都是「停」（`key_intent`）；自动录音刚停时
            // 到的按键（同一下的余波、双击的第二下）也当「停」吃掉，不开新录音、不切模式。
            let Some(intent) = route_key(signal, recording, auto_recording, auto_stopped_at, Instant::now())
            else {
                log::info!("自动录音刚停，这一下按键当作「停」，不开新录音");
                continue;
            };
            // 提示音按**动作之前**的模式判（见 `cue::for_intent`）。
            // 结束音不在这里响，在 `finish()` 里关掉麦克风之后响。
            let beep = cue::for_intent(intent, config::get().talk_mode);
            match intent {
                // 正在录音时收到双击：只切模式，**不要停**——否则「快速点两下」
                // 会把刚开的那段录成 0.2 秒碎片（会被当噪音丢掉）。
                hotkey::Intent::SwitchToConversation => {
                    log::info!("双击右 Command → 切到对话模式（这一段继续录）");
                    set_mode(config::TalkMode::Conversation);
                    // 补一声，和第一下的开始音凑成「嘟、嘟」。
                    record_cue(beep);
                }
                hotkey::Intent::End => {
                    log::debug!("收到触发事件：结束这一段");
                    state = finish(state, &store, asr.as_ref(), None)?;
                    if auto_recording {
                        auto_stopped_at = Some(Instant::now());
                    }
                }
                hotkey::Intent::Begin { set_conversation } => {
                    log::debug!("收到触发事件：开始一段（{signal:?}）");
                    // 用户自己按键 = 接管：还没开成的自动开麦请求作废（没有时是空操作）。
                    voiceprint::automic::cancel();
                    // ⚠️ **打断优先于开始录音。** 用户按这一下键的意思是
                    // 「别说了，听我说」——工作线程那边可能正在播上一轮的回答。
                    // 先掐掉播放再开麦克风，顺序反了就会先录到自己正在放的
                    // 声音（AEC 那一格 T3.4.0 实测残留单字，见 ADR-0007 §4.3.0）。
                    // 输入法模式下不会有东西在播，但照样调一次：
                    // 代价是一次 mutex 尝试，收益是「刚切回输入法时那段没播完的
                    // 音频」也会被掐掉。
                    if talk::stop_playback() {
                        log::info!("对话被打断，开始听下一句");
                    }
                    // 宿主排队的播报也一并作废（B7：按键打断清空队列）。
                    // 独立模式下队列恒空，这一步是空操作。
                    host::on_barge_in();
                    // 还在等边车的上一轮回答靠这个序号知道「用户已经开口了」，
                    // 从而作废自己，不在用户说话时开始播（见 talk::await_sidecars_for_turn）。
                    talk::note_recording_started();
                    if let Some(conversation) = set_conversation {
                        let mode = if conversation {
                            config::TalkMode::Conversation
                        } else {
                            config::TalkMode::InputMethod
                        };
                        // 单击 = 输入法、双击 = 对话。**在「开始」这一刻定模式**，
                        // 因为 `finish()` 是结束时才读配置的——如果等到松开才定，
                        // 双击选出来的对话模式会被「停止」那一下抹掉。
                        set_mode(mode);
                    }
                    // **顺序有讲究**：先定模式（可能刚建好会话），再推会话相位，
                    // 最后才开麦克风。反过来的话，双击切对话时这一轮的
                    // `begin_turn` 会落在一个还不存在的会话上。
                    if config::get().talk_mode == config::TalkMode::Conversation {
                        ensure_session_listening(config::get().talk_lang);
                    }
                    // 与 Agent24 断开且没回独立模式（B5）：**停听**。
                    // 播放照样已经掐掉（上面），只是不开麦克风，并提示一句。
                    // 独立版永远在 Standalone，这个分支走不到。
                    if !host::listening_allowed(host::state()) {
                        host::notice_disconnected(config::get().talk_lang);
                        continue;
                    }
                    state = match begin(&store) {
                        Ok(s) => {
                            last_heartbeat = Instant::now();
                            // **麦克风真的开了才响**：jason 要的是「告诉我话筒打开了」，
                            // 开麦失败时响一声就是在报喜不报忧。没听到声 = 没在录。
                            record_cue(beep);
                            s
                        }
                        Err(e) => {
                            log::error!("开始录音失败: {e:#}");
                            State::Idle
                        }
                    };
                }
            }
            continue;
        }
        // 声纹场景的自动开麦：提示念完后投递的请求，空闲时取走开麦。
        // 有声音在播（对话回答 / 别的提示）时先不开，请求留着等。
        if matches!(state, State::Idle) {
            if let Some(purpose) = voiceprint::automic::take_ready(talk::is_playing()) {
                if let Some(s) = begin_auto(&store, purpose) {
                    state = s;
                    last_heartbeat = Instant::now();
                    continue;
                }
            }
        }
        // 没有事件的时候别空转
        std::thread::sleep(Duration::from_millis(20));
    }

    // ⚠️ 主循环是**不退出**的（`loop {}`，只能被信号杀掉），所以这里没有
    // 「退出前收尾」可写：挂在 loop 之后的清理代码是死代码。
    // 通话的统计因此每轮就写进日志（见 `answer_out_loud` 的 info 行），
    // 而不是等一个永远不会到来的退出点。
}

/// 响一声录音提示音；设置里关掉了（`record_cue: false`）就不响。
/// 每次现读配置，设置窗口里切一下立刻生效。
fn record_cue(cue: Option<cue::Cue>) {
    if let Some(c) = cue {
        if config::get().record_cue {
            cue::play(c);
        }
    }
}

fn begin(store: &store::Store) -> Result<State> {
    let t0 = Instant::now();
    // 口令门快照：按下的这一刻（松键时再拍一张，取并集）
    let gate_at_press = gate_snapshot();
    log::debug!("打开麦克风……（首次运行时 macOS 会在此弹出权限请求）");
    // **一次读完，两处都用这一份快照。**
    //
    // 每次录音才读配置，所以菜单里换设备立刻生效，不用重启。
    // 但设备和识别语言必须来自**同一时刻**：`Recorder::start` 可能要花
    // 好几秒（首次运行时 macOS 在这里弹权限框），期间用户改了识别语言、
    // 或者泰语模型刚好下载完成自动切了过去，事后再读就把这段音频
    // 送去了另一个引擎——而用户按下录音键时看到的还是旧设置。
    let cfg = config::get();
    let recorder = audio::Recorder::start(cfg.input_device.as_deref())?;
    let session = store.begin()?;
    tray::set(tray::Status::Recording);
    println!("● 开始录音…… 再按一次停止");
    log::debug!("录音启动耗时 {:.0}ms", t0.elapsed().as_secs_f32() * 1000.0);
    Ok(State::Recording {
        session,
        recorder,
        started: Instant::now(),
        asr_lang: cfg.asr_lang,
        gate_at_press,
        auto: None,
    })
}

/// 自动录音裁掉开头之后的临时 wav（交给 ASR 与声纹），drop 时删掉。
struct TrimmedWav(std::path::PathBuf);

impl Drop for TrimmedWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 自动录音：把 raw 从开口前 100 ms 起另写一份临时 wav（开始提示音、提示的尾音不进声纹与 ASR，
/// grok 复核 Medium 5）。raw 本身不动。不用裁（开口很早）或裁失败 → None，调用方用整段。
fn trim_for_auto(store: &store::Store, committed: &store::Committed, onset_secs: f32) -> Option<TrimmedWav> {
    let start = voiceprint::automic::trim_start_sample(onset_secs);
    if start == 0 {
        return None;
    }
    let run = || -> Result<TrimmedWav> {
        let dir = store.root().join("derived").join(".auto-trim");
        std::fs::create_dir_all(&dir)?;
        let out = TrimmedWav(dir.join(format!("{}.wav", committed.content_hash)));
        let samples: Vec<i16> = hound::WavReader::open(&committed.path)?
            .into_samples::<i16>()
            .collect::<std::result::Result<_, _>>()?;
        let mut w = hound::WavWriter::create(&out.0, store::wav_spec())?;
        for &x in samples.get(start..).unwrap_or(&[]) {
            w.write_sample(x)?;
        }
        w.finalize()?;
        Ok(out)
    };
    match run() {
        Ok(t) => Some(t),
        Err(e) => {
            log::warn!("自动录音裁开头失败，用整段: {e:#}");
            None
        }
    }
}

/// 按键在录音中/空闲时被判成什么。**自动开的麦里任何一下都是「停」**——
/// 包括双击（按键开的麦里双击只切模式、继续录）：自动录音是程序替用户开的，
/// 用户一按键就是要它停，不是再开一段、也不是切模式。
fn key_intent(signal: hotkey::Signal, recording: bool, auto_recording: bool) -> hotkey::Intent {
    if recording && auto_recording {
        return hotkey::Intent::End;
    }
    hotkey::intent(signal, recording)
}

/// 自动录音结束后多久之内到的按键算「停」的余波。双击两下相隔最多 500 ms
/// （`hotkey::DOUBLE_TAP_MAX_MS`），再留 100 ms 余量。
const AUTO_STOP_GRACE: Duration = Duration::from_millis(600);

/// 一下按键该怎么处理。`None` = 吃掉：上一段自动录音刚停（`auto_stopped_at` 起
/// [`AUTO_STOP_GRACE`] 之内），这一下是用户在停那段录音（含双击的第二下），
/// 不能变成下一轮的「开始」（grok 复核 High 2）。
fn route_key(
    signal: hotkey::Signal,
    recording: bool,
    auto_recording: bool,
    auto_stopped_at: Option<Instant>,
    now: Instant,
) -> Option<hotkey::Intent> {
    if !recording && auto_stopped_at.is_some_and(|t| now.saturating_duration_since(t) <= AUTO_STOP_GRACE) {
        return None;
    }
    Some(key_intent(signal, recording, auto_recording))
}

/// 自动开麦的那一刻这件事还要不要做：意图还是那一代 / 还有待确认，且没有断开停听。
fn auto_mic_still_wanted(purpose: voiceprint::automic::Purpose) -> bool {
    use voiceprint::automic::Purpose;
    use voiceprint::session::IntentKind;
    if !host::listening_allowed(host::state()) {
        return false;
    }
    let (kind, gen) = voiceprint::session::current();
    match purpose {
        Purpose::Enroll { gen: g, .. } => kind == IntentKind::Enroll && gen == g,
        Purpose::VerifyOnce { gen: g } => kind == IntentKind::VerifyOnce && gen == g,
        Purpose::Passphrase { target } => {
            kind == IntentKind::None
                && passphrase_required_now()
                && current_pending_target() == Some(target)
        }
    }
}

/// 声纹场景自动开麦：和按键开麦走同一条 `begin()`（同样落 raw、同样的开始提示音、
/// 菜单栏录音标记），只多挂一个端点检测。开不了 / 不再需要就返回 None。
fn begin_auto(store: &store::Store, purpose: voiceprint::automic::Purpose) -> Option<State> {
    if !auto_mic_still_wanted(purpose) {
        log::info!("自动开麦请求已经不需要了（{purpose:?}），不开");
        return None;
    }
    // 和按键开麦一样：还在等边车的上一轮回答看到这个就作废自己，不在用户说话时开播。
    talk::note_recording_started();
    match begin(store) {
        // 开麦（`Recorder::start`）可能卡一会儿（权限框、设备启动）：期间和 Agent24 断开、
        // 变成停听，就不录了（grok 复核 Low 7）。录音器与未提交的段随 drop 关掉，
        // 和「录音过短丢弃」一样不落 raw。
        Ok(State::Recording { .. }) if !host::listening_allowed(host::state()) => {
            log::info!("开麦期间与 Agent24 断开（停听），这次自动录音作废");
            tray::set(tray::Status::Idle);
            None
        }
        Ok(State::Recording { session, recorder, started, asr_lang, gate_at_press, .. }) => {
            log::info!("自动开麦（{purpose:?}）：说完会自动停，按录音键也能停");
            record_cue(Some(cue::start_for(config::get().talk_mode)));
            Some(State::Recording {
                session,
                recorder,
                started,
                asr_lang,
                gate_at_press,
                auto: Some(AutoRec { purpose, ep: voiceprint::automic::Endpointer::new() }),
            })
        }
        Ok(s) => Some(s),
        Err(e) => {
            log::error!("自动开麦失败: {e:#}");
            None
        }
    }
}

/// `stop` = 端点检测停下的原因（自动开的麦）；按键停 / 到录音上限为 None。
fn finish(
    state: State,
    store: &store::Store,
    asr: &dyn engine::AsrEngine,
    stop: Option<voiceprint::automic::StopReason>,
) -> Result<State> {
    let State::Recording {
        mut session,
        recorder,
        started,
        asr_lang,
        gate_at_press,
        auto,
    } = state
    else {
        return Ok(state);
    };
    // 松键那一刻：这一轮分段耗时的 t0（「说完到听到」从这里起算）。
    let t_release = Instant::now();
    // 口令门的快照也在这一刻取（#164 评审 B2.1），并与按下时那张取并集（grok 复核）：
    // 这一轮要不要截下，按「按下或松开时」的状态定；之后 ASR 慢、待确认在转写期间过期，
    // 也照样截下——口令不能因为过期就上屏。
    let gate = release_gate(gate_at_press);

    // 收尾：把停止瞬间还在缓冲里的采样也写进去
    let tail = recorder.drain();
    if !tail.is_empty() {
        session.write(&tail)?;
    }
    drop(recorder);
    // 结束音在**关掉麦克风之后**响——早于这里就会被录进这一段的结尾。
    // 过短丢弃 / 按键确认那条路也照样响：麦克风确实关了，声音如实反映这件事。
    // 模式在结束时不会变，所以就按此刻的模式挑（与 `cue::for_intent(End)` 同一判据）。
    record_cue(Some(cue::end_for(config::get().talk_mode)));

    let auto = auto.map(|a| voiceprint::automic::Done {
        purpose: a.purpose,
        reason: stop,
        heard_speech: a.ep.heard_speech(),
        speech_secs: a.ep.speech_secs(),
        onset_secs: a.ep.onset_secs(),
    });
    finish_recorded(session, started, asr_lang, t_release, gate, store, asr, auto)
}

/// 松键之后、麦克风已经关掉的那一半：短按确认 / 提交 raw / 转写 / 口令门 / 上屏……
///
/// 从 `finish` 拆出来是为了**可测**（#164 评审 B3）：录音器要真麦克风，这一半不用，
/// 测试可以拿一段写好的 `store::Session` + 假 ASR 走守护进程同一条路径。
///
/// `auto` = 这一段是声纹场景自动开的麦（按键开的为 None，行为与原来一样）。
#[allow(clippy::too_many_arguments)]
fn finish_recorded(
    session: store::Session,
    started: Instant,
    asr_lang: asr::AsrLang,
    t_release: Instant,
    gate: voiceprint::session::GateSnapshot,
    store: &store::Store,
    asr: &dyn engine::AsrEngine,
    auto: Option<voiceprint::automic::Done>,
) -> Result<State> {
    let secs = session.duration_secs();
    // 自动开的麦不管多短都**不是**短按确认（grok 复核 High 3）：用户在自动开麦后马上按键
    // 是「停」，绝不能被当成对待确认的同意。没开口的按「没听到」收尾（下面）。
    if secs < 0.3 && auto.is_none() {
        // **「按一下录音键」就是确认。**
        //
        // 推键式架构里，麦克风只在按键时开，所以「说确认」必须先从按键开始。
        // 于是「按一下键（不说话）」和「按键 + 说确认」是同一串动作的前半截，
        // 用一个很短、里面不可能有语音的录音把它们区分开：
        //   · 短按 → 没说话 → 当成**按键确认**
        //   · 按键后说话 → 有转写 → 交给 `classify_confirmation` 判词
        // 这也正是原来「录音过短（<0.3s）丢弃」那条路的复用——
        // 那个长度里本来就不可能有话。
        //
        // **口令开关开着时短按不能确认**（PR3）：0.3 秒里不可能说出口令，
        // 短按放行等于 `voiceprint_confirm` 没开。改为念「请说口令确认」，
        // 待确认保留（让用户在过期前张嘴说口令）。路由判据是纯函数
        // `voiceprint::session::short_press_blocked`，有真值表钉住。
        // 「有待确认」= 本地**或**宿主任何一边有（#164 评审 B1：附着时只看宿主那边，
        // 留在本地槽里的待确认就会被下面的 `has_pending()` 分支短按放行）。
        // 现读一次（grok 复核）：松键之后才打开的开关、录音中才冒出的待确认也算。
        let confirm_now = gate.confirm_on || passphrase_required_now();
        let pending_now = gate.any_pending() || has_pending() || host::has_awaiting();
        if voiceprint::session::short_press_blocked(confirm_now, pending_now) {
            log::info!("短按录音键，但口令确认开着 → 不确认，等用户说口令");
            speak_notice(&config::get(), "请说口令确认");
            tray::set(tray::Status::Idle);
            return Ok(State::Idle);
        }
        if attached_keypress_confirm() {
            tray::set(tray::Status::Idle);
            return Ok(State::Idle);
        }
        if has_pending() {
            let cfg = config::get();
            if let Some(pending) = take_pending() {
                log::info!("短按录音键 → 确认「{}」", pending.hit.phrase);
                println!("✔ 已确认（按键）");
                run_confirmed(store, &cfg, pending);
                tray::set(tray::Status::Idle);
                return Ok(State::Idle);
            }
        }
        log::warn!("录音过短（{secs:.1}s），丢弃");
        tray::set(tray::Status::Idle);
        return Ok(State::Idle);
    }
    // 自动开的麦一直没听到开口（端点检测 5 s 超时，或没开口就被按键停了 / 很短）：
    // raw 照常提交（存储层不变量），不转写，按场景收尾。
    if let Some(done) = auto.filter(|d| !d.heard_speech) {
        match session.commit() {
            Ok(c) => log::debug!("自动录音没开口，raw 已提交 {}", c.path.display()),
            Err(e) => log::error!("提交 raw 音频失败: {e:#}"),
        }
        auto_turn_unheard(&config::get(), done);
        tray::set(tray::Status::Idle);
        return Ok(State::Idle);
    }
    // 过短丢弃 / 按键确认之后才开表：那些不是「一轮」。
    let turn_mode = if config::get().talk_mode == config::TalkMode::Conversation {
        "conversation"
    } else {
        "input_method"
    };
    let turn_id = timings::begin_at(t_release, turn_mode, Some((secs * 1000.0) as u64), asr.name());
    // 输入法模式的分段耗时 + 系统快照（`src/input_timings.rs`）。只在输入法模式记；
    // 采样不起子进程、拿不到的字段省略，绝不影响这一轮。
    let mut itr = (turn_mode == "input_method").then(|| {
        input_timings::InputRecord::new(asr.name(), Some((secs * 1000.0) as u64), input_timings::capture())
    });
    tray::set(tray::Status::Transcribing);

    // raw 先落盘并走完提交协议，再谈转写。
    // 转写失败不能影响原始音频——这是 README「先存后分流」的执行点。
    let t_commit = Instant::now();
    let committed = session.commit().context("提交 raw 音频失败")?;
    log::debug!(
        "raw 已提交 ({:.0}ms): {}",
        t_commit.elapsed().as_secs_f32() * 1000.0,
        committed.path.display()
    );
    println!("✓ 已保存 {secs:.1}s 录音");
    if let Some(r) = itr.as_mut() {
        r.key_to_commit_ms = Some(input_timings::ms(t_release.elapsed()));
    }

    log::debug!("ASR 开始（距松键 {:.0}ms）", t_release.elapsed().as_secs_f32() * 1000.0);
    input_timings::begin_asr();
    let t_asr = Instant::now();
    // 自动开的麦：交给 ASR 与声纹的那份裁掉开口前的提示音段（raw 落盘保留全段）
    let trimmed = auto.and_then(|d| d.onset_secs).and_then(|o| trim_for_auto(store, &committed, o));
    let work_path: &std::path::Path = trimmed.as_ref().map_or(&committed.path, |t| t.0.as_path());
    let transcribed = asr.transcribe(work_path, asr_lang);
    timings::mark(timings::Stage::AsrDone);
    let asr_elapsed = t_asr.elapsed();
    let asr_probe = input_timings::take_probe();
    let asr_fallback = input_timings::take_fallback();
    log::debug!(
        "ASR 结束 {:.0}ms（拉起→首字节 {:?}ms，spawn {:?}ms，后端退回 {asr_fallback}）",
        asr_elapsed.as_secs_f32() * 1000.0,
        asr_probe.and_then(|p| p.first_byte_ms),
        asr_probe.map(|p| p.spawn_ms),
    );
    if let Some(r) = itr.as_mut() {
        r.set_asr(asr_elapsed, asr_probe, asr_fallback);
    }
    match transcribed {
        Ok(t) if !t.text.is_empty() => {
            log::debug!(
                "转写耗时 {:.2}s，语种 {}",
                t_asr.elapsed().as_secs_f32(),
                t.lang.as_deref().unwrap_or("?")
            );
            let raw_text = paste::sanitize(&t.text);

            // —— 声纹口令守卫（PR3）：转写完成、**纠错与上屏之前**，按松键时的快照截下这一轮 ——
            //
            // 被截下的轮次（录入样本 / 验证一次 / 口令 / 取消句）**不上屏、不进剪贴板、
            // 不进知识库与 routes、不走指令表和对话、不发宿主**；raw 音频在上面已经照常提交落盘
            // （存储层不变量，不动）。排在术语纠错**之前**（#164 评审 B2.2）：否则口令原文
            // 会被送进纠错边车、改动时还会被那行 INFO 日志原样写进 agentear.log，
            // 而且验证判的是「纠错后」的文字。日志只写 reason_code 与分数，不写转写原文。
            if voiceprint_gate(store, &gate, work_path, &raw_text, auto.as_ref()) {
                if let Some(r) = itr.take() {
                    r.finish("voiceprint");
                }
                timings::finish("voiceprint");
                tray::set(tray::Status::Idle);
                return Ok(State::Idle);
            }

            // 术语纠错。**默认关**，开了也只是尽力而为：
            // 边车没起、超时、返回垃圾，一律退回原文继续上屏——
            // 用户宁可拿到一句有错别字的话，也不想按完键什么都没有。
            let cfg = config::get();
            let t_correct = Instant::now();
            if cfg.correct_terms {
                log::debug!("纠错 开始");
            }
            let (text, corrected) = if cfg.correct_terms {
                // 测试接缝：记一次「这一轮走到了纠错」（纠错器在测试里连不上边车，
                // 不发请求，没法从对端数）——钉住被截下的轮次不纠错（#164 评审 B2.2）
                #[cfg(test)]
                test_seams::CORRECTIONS.with(|c| c.set(c.get() + 1));
                let t_fix = Instant::now();
                let url = cfg.llm_url.as_deref().unwrap_or(correct::DEFAULT_URL);
                // 每次都重新读术语表：用户改完下次录音即生效，不用重启。
                let tb = terms::load(store.root());
                match correct::Corrector::with_terms(url, &tb).correct(&raw_text) {
                    Some(fixed) if fixed != raw_text => {
                        log::info!("术语纠错 {:.1}s: {raw_text:?} → {fixed:?}",
                                   t_fix.elapsed().as_secs_f32());
                        (paste::sanitize(&fixed), true)
                    }
                    // 模型认为不用改，或者纠错不可用。两种都走原文，
                    // 区别只在日志——对用户是同一件事。
                    Some(_) => (raw_text.clone(), false),
                    None => (raw_text.clone(), false),
                }
            } else {
                (raw_text.clone(), false)
            };

            if cfg.correct_terms {
                log::debug!("纠错 结束 {:.0}ms", t_correct.elapsed().as_secs_f32() * 1000.0);
                if let Some(r) = itr.as_mut() {
                    r.correct_ms = Some(input_timings::ms(t_correct.elapsed()));
                }
            }

            println!("\n{text}\n");
            // 派生数据落盘。失败只记日志——raw 还在，随时可以重算，
            // 不值得为它中断上屏
            let t_store = Instant::now();
            match store.write_transcript(&committed.content_hash, &text) {
                Ok(p) => log::debug!("转写已存 {}", p.display()),
                Err(e) => log::error!("写转写文件失败（不影响剪贴板与上屏）: {e:#}"),
            }
            // 纠错是**有损**的：模型可能改错、可能过度改写。真改了就把
            // 改之前的也留一份，否则出问题时分不清是 ASR 错了还是 LLM 改坏了。
            // 没改就不写——每次录音多一个内容相同的文件纯属噪音。
            if corrected {
                match store.write_raw_transcript(&committed.content_hash, &raw_text) {
                    Ok(p) => log::debug!("纠错前的原始转写已存 {}", p.display()),
                    Err(e) => log::error!("写原始转写失败: {e:#}"),
                }
            }

            // —— 标签识别 + routes 落盘 ——
            //
            // **无条件写一条 routes 记录**，即使标签是 unknown、即使边车没起。
            // routes 是「这段话被判成了什么」的本地权威记录（架构边界 B6），
            // 它的价值不取决于判得准不准——判成 unknown 也是一条有用的记录，
            // 而缺一条记录会让这段音频在下游彻底消失。
            //
            // 和纠错一样：这一层的任何失败都不能挡住上屏，所以它在
            // 剪贴板与上屏**之前**做完，失败只记日志。
            let routes_a = t_store.elapsed();
            log::debug!("标签 开始");
            let t_label = Instant::now();
            let classified = if cfg.correct_terms {
                // 复用纠错的开关：两者都要边车，分开设两个开关只会让
                // 「为什么没生效」多一种可能。边车没起时 classify 自己会落 unknown。
                let url = cfg.llm_url.as_deref().unwrap_or(correct::DEFAULT_URL);
                label::Classifier::new(url).classify(&text)
            } else {
                // 没开边车功能时**仍然认显式标记**——它是纯本地字符串匹配，
                // 不需要模型。用户说了「这是一个 idea」就该进知识库，
                // 不该因为他没装 7.8 GB 的 LLM 就一并丢掉。
                // 没明说的落 unknown，记录本身仍然要写。
                label::explicit_only(&text)
            };
            log::debug!("标签 结束 {:.0}ms", t_label.elapsed().as_secs_f32() * 1000.0);
            if let Some(r) = itr.as_mut() {
                r.label_ms = Some(input_timings::ms(t_label.elapsed()));
            }
            let t_routes_b = Instant::now();
            let route = route::Route::new(
                &committed.content_hash,
                classified.label,
                classified.source,
                &text,
            );
            let route_written = match store.write_route(&route) {
                Ok(p) => {
                    log::info!(
                        "标签 {}（{}）→ {}",
                        classified.label.as_str(),
                        match classified.source {
                            label::Source::Explicit => "用户明说",
                            label::Source::Model => "模型推断",
                        },
                        p.display()
                    );
                    true
                }
                Err(e) => {
                    log::error!("写 routes 记录失败（不影响剪贴板与上屏）: {e:#}");
                    false
                }
            };

            // —— 知识库投递 ——
            //
            // **入队在投递之前**：进程要是在投递中途被杀，marker 还在，
            // 下次启动会补上。反过来（失败了才入队）就有一个「既没成功
            // 也没入队」的洞（`deliver` 的模块文档展开说了）。
            //
            // 真正的投递排在剪贴板/上屏**之后**——任何下游都不能挡住上屏。
            //
            // `routes/` 没写成就整段跳过：投递状态要回写到那份记录里，
            // 记录不存在的话投出去的东西无从追溯，队列里的 marker 也会
            // 指向一条读不出来的 route。
            let sink = (cfg.kb_enabled && route_written)
                .then(|| kb::FileSink::new(store.root(), cfg.kb_root(store.root())));
            if sink.is_some() {
                if let Err(e) = deliver::enqueue(store, &route) {
                    // 入队失败 = 这条投递失败后不会被自动补投。用户得知道，
                    // 否则他会以为链路是通的。`--replay-kb` 能补回来。
                    log::error!("加入投递队列失败，这条不会自动重试（可跑 --replay-kb 补投）: {e:#}");
                }
            }
            if let Some(r) = itr.as_mut() {
                r.routes_kb_ms = Some(input_timings::ms(routes_a + t_routes_b.elapsed()));
            }
            // —— 翻译输入（输入法模式的输出属性）——
            //
            // 只改「上屏的是哪段文字」：转写文件 / routes / kb / 指令表看到的永远是原文。
            // **任何失败都退回原文**（`translate::text_to_deliver` 保证），日志写原因。
            let t_translate = Instant::now();
            let delivered = deliver_text(store, &cfg, &committed.content_hash, &text);
            if let Some(r) = itr.as_mut() {
                // 没开翻译时 `deliver_text` 只是复制字符串，不记（省略比记一个 0 诚实）。
                if cfg.input_translate != config::InputTranslate::Off {
                    r.translate_ms = Some(input_timings::ms(t_translate.elapsed()));
                }
            }
            log::debug!("上屏 开始（距松键 {:.0}ms）", t_release.elapsed().as_secs_f32() * 1000.0);
            let t_deliver = Instant::now();
            // 先进剪贴板再谈上屏。上屏失败还能手动 ⌘V，顺序反过来就没有退路了。
            match copy_to_clipboard(&delivered.text) {
                Ok(()) => {
                    // 测试里不发 ⌘V（剪贴板在测试里也只记到内存，见 `copy_to_clipboard`）
                    let pasted = if paste::enabled() && !cfg!(test) {
                        match paste::paste() {
                            Ok(()) => " → 已上屏",
                            Err(e) => {
                                log::error!("自动上屏失败（文本仍在剪贴板，可手动 ⌘V）: {e:#}");
                                ""
                            }
                        }
                    } else {
                        ""
                    };
                    println!(
                        "（已复制到剪贴板{pasted}，全程 {:.1}s）\n",
                        started.elapsed().as_secs_f32()
                    );
                }
                Err(e) => log::error!("写剪贴板失败: {e:#}"),
            }
            log::debug!("上屏 结束 {:.0}ms", t_deliver.elapsed().as_secs_f32() * 1000.0);
            if let Some(r) = itr.as_mut() {
                r.deliver_ms = Some(input_timings::ms(t_deliver.elapsed()));
                r.set_delivered(t_release.elapsed());
            }

            // 用户已经拿到文字了，这一步慢一点、失败了都不影响他。
            let t_index = Instant::now();
            if let Some(sink) = sink {
                // 索引每次现开：SQLite 连接开销是微秒级，而把一个
                // `Connection`（非 Sync）一路穿过状态机会让线程模型变复杂。
                // 打不开就只是没索引——L2 随时可以 `--reindex` 重建。
                let ix = index::Index::open(store.root())
                    .map_err(|e| log::error!("索引打不开（可用 --reindex 重建）: {e:#}"))
                    .ok();
                deliver::attempt(store, &sink, &route, ix.as_ref());
            }
            if let Some(mut r) = itr.take() {
                r.index_ms = Some(input_timings::ms(t_index.elapsed()));
                r.finish("ok");
            }

            // —— 语音指令表（本地快路径）——
            //
            // **排在 LLM 之前**：命中的指令在本地 0ms 执行完，不用等模型
            // （省 0.7–0.9s，断网也能用）。没命中就照常走对话——
            // 开放式的句子本来就该由 LLM 理解，指令表只认用户声明过的那几条。
            //
            // ⚠️ **上屏/剪贴板在前面已经做完了**，所以指令轮次也不丢文字。
            // 一次性翻译（「翻译成英文：……」）已经在上屏前执行完了，不再走指令表：
            // 否则指令轮次会把同一句再执行一遍。
            if delivered.consumed_by_translate_command {
                timings::finish("ok");
                tray::set(tray::Status::Idle);
                return Ok(State::Idle);
            }
            if cfg.commands_enabled {
                match run_command_turn(store, &cfg, &text, &committed.content_hash) {
                    CommandTurn::Handled => {
                        timings::finish("command");
                        tray::set(tray::Status::Idle);
                        return Ok(State::Idle);
                    }
                    // 待确认的向外动作**已经念给用户了**，这一轮到此为止：
                    // 不往下走 LLM（用户刚才是在下指令，不是聊天），
                    // 也不当作没命中。
                    CommandTurn::Asked => {
                        timings::finish("command");
                        tray::set(tray::Status::Idle);
                        return Ok(State::Idle);
                    }
                    CommandTurn::NotMine => {}
                }
            }

            // —— 通话形态：说一句、答一句 ——
            //
            // **排在最后**，和知识库投递同一个道理：文字已经进了剪贴板、
            // 也上了屏，语音这条路慢一点或者失败都不会让用户白说一次。
            // 默认关（`talk_enabled`），所以已发布用户的链路一个字节都没变。
            // **只有对话模式才出声。** 模式是每轮现读的，所以菜单里切一下
            // 对下一轮立刻生效，不用重启（输入法模式走的就是 M1 那条老路）。
            if cfg.talk_mode == config::TalkMode::Conversation {
                // 这一轮用哪个语言，**在配置里读**：菜单改了下一轮生效，
                // 这就是 jason 要的「过程中可以随时切」。
                //
                // ⚠️ **必须 spawn，不能同步调用**（2026-09-20 codex 复查揪出的真
                // bug，见 ADR-0007 §8）：`answer_out_loud` 一路阻塞到播放结束，
                // 而这里是 `worker()` 主循环内部——那个循环是唯一读录音键事件
                // （`rx.try_recv()`）的地方。同步调用会让 worker 线程卡在
                // `play_blocking()` 里回不了循环顶部，于是播放期间按录音键这个
                // "V1 打断入口"永远等不到被处理的那一刻，只有播完之后才会读到
                // 那次按键——**打断形同虚设**。
                // `talk::PLAYING`/`stop_playback()` 与 `TALK_SESSION` 都已经是
                // 跨线程安全的设计（mutex 保护），`session.rs::begin_turn()` 的
                // `Phase::Speaking` 分支也是专门为"播放中又按下录音键"这个场景写的
                // ——问题只在这个调用点从没真的跑在另一个线程上，那些设计因此
                // 从未被触发过。spawn 之后，worker 循环立刻能回到 `rx.try_recv()`，
                // 用户按键时 `Intent::Begin` 分支会先 `stop_playback()` 掐掉这个
                // 线程正在放的声音，再开新一段录音。
                //
                // ⚠️ **先等边车**（2026-09-26 jason 实测的 bug）：双击切进对话模式的
                // 那一刻才在后台拉 LLM/TTS，而这一轮说完就来请求——TTS 还在加载，
                // 第一轮必然失败。等待放在这条回答线程里，**worker 照样能读按键**。
                let cfg_owned = cfg.clone();
                let text_owned = text.clone();
                let talk_lang = cfg.talk_lang;
                let seq = talk::recording_seq();
                let meta = TurnMeta {
                    content_hash: Some(committed.content_hash.clone()),
                    asr_lang: t.lang.clone(),
                };
                // 整个回答（等边车 → 逐句合成 → 最后一句播完）算一次说话会话：
                // 句间空档里声纹场景的自动开麦也得等着（grok 复核 High 1）。
                let speaking = talk::speaking_session();
                std::thread::spawn(move || {
                    let _speaking = speaking;
                    // 回答线程接着这一轮的表往下打点（等边车的时间也算在「说完到听到」里——
                    // 用户确实在等它）。
                    timings::bind(turn_id);
                    if talk::await_sidecars_for_turn(seq) {
                        answer_out_loud(&cfg_owned, &text_owned, talk_lang, Some(&meta));
                    } else {
                        timings::finish("failed");
                    }
                });
            } else {
                // 输入法模式：这一轮到上屏为止，只有 ASR 这一段。
                timings::finish("ok");
            }
        }
        Ok(_) => {
            if let Some(r) = itr.take() {
                r.finish("empty");
            }
            timings::finish("empty");
            log::warn!("转写结果为空（这段音频可能没有语音）");
            // 自动开的麦：按「没听到」收尾，别让录入 / 验证一次停在半路
            if let Some(done) = auto {
                auto_turn_unheard(&config::get(), done);
            }
        }
        // raw 已经安全落盘，转写失败只是丢了一次派生结果，可以重跑
        Err(e) => {
            if let Some(r) = itr.take() {
                r.finish("failed");
            }
            timings::finish("asr_failed");
            log::error!("转写失败（raw 音频已保留，可重试）: {e:#}");
            if let Some(done) = auto {
                auto_turn_unheard(&config::get(), done);
            }
        }
    }

    tray::set(tray::Status::Idle);
    Ok(State::Idle)
}

/// 这一轮实际上屏的文字。
struct Delivered {
    text: String,
    /// 命中了一次性翻译指令（「翻译成英文：……」），已经处理完，不再走指令表。
    consumed_by_translate_command: bool,
}

/// 决定上屏哪段文字：
///
/// 1. **一次性翻译指令**（任何模式）：「翻译成英文：……」→ 只翻译槽位、上屏译文，
///    不改配置。翻译失败时上屏**槽位原文**（用户要的是那段话，不是「翻译成英文」这几个字）。
///    有待确认的向外动作时不判（这一轮是在答复它）。
/// 2. **持续翻译**：输入法模式且 `input_translate != off` → 翻译整句。对话模式不翻译。
/// 3. 其余：原文。
///
/// 译文另存 `derived/translations/`（失败只记日志）。
fn deliver_text(store: &store::Store, cfg: &config::Config, content_hash: &str, text: &str) -> Delivered {
    let plain = |t: &str| Delivered { text: t.to_string(), consumed_by_translate_command: false };
    // 这一轮的指令命中（翻译相关）。指令表读不出来 / 关了 = 没有指令。
    let mut intent = None;
    if cfg.commands_enabled {
        // 有待确认的向外动作时：这句要是确认/取消，归指令轮次处理，翻译不插手；
        // 要是「别的话」，指令轮次本来就会作废待确认再把它当新指令，
        // 所以这里在**消费它之前**先作废（否则指令轮次会再执行一遍 → 翻两次，L2）。
        let pending_answer = has_pending()
            && !matches!(commands::classify_confirmation(text), commands::Reply::Other);
        if pending_answer {
            return plain(text);
        }
        {
            if let Ok(list) = commands::load(store.root()) {
                if let Some(hit) = commands::match_text(&list, text) {
                    intent = commands::translate_intent(&hit).map(|i| (hit.phrase.clone(), i));
                }
            }
        }
    }
    match intent {
        Some((phrase, commands::TranslateIntent::Once(target, slot))) => {
            if has_pending() {
                drop_pending("用户说了别的话，不是确认");
                println!("（刚才那条待确认已作废）");
            }
            log::info!("一次性翻译指令「{phrase}」→ {}，槽位 {slot:?}", target.as_str());
            let out = translate_and_record(store, cfg, content_hash, &slot, target);
            return Delivered { text: out, consumed_by_translate_command: true };
        }
        // 持续开关类指令（「关闭翻译」「翻译成英文」无槽位…）本身不送 LLM、不上屏译文：
        // 光标处是用户说的那句原话，随后指令轮次执行开关（L1）。
        Some((phrase, _)) => {
            log::info!("翻译开关指令「{phrase}」：这一句不翻译，原文上屏");
            return plain(text);
        }
        None => {}
    }
    if cfg.talk_mode == config::TalkMode::InputMethod {
        if let Some(target) = cfg.input_translate.target() {
            return Delivered {
                text: translate_and_record(store, cfg, content_hash, text, target),
                consumed_by_translate_command: false,
            };
        }
    }
    plain(text)
}

fn translate_and_record(
    store: &store::Store,
    cfg: &config::Config,
    content_hash: &str,
    text: &str,
    target: translate::Target,
) -> String {
    let (out, translated) = translate::text_to_deliver(cfg, text, target);
    if let Some(tr) = translated {
        println!("🌐 → {}：{tr}", target.as_str());
        if let Err(e) = store.write_translation(content_hash, target.as_str(), &tr) {
            log::error!("写译文文件失败（不影响上屏）: {e:#}");
        }
    }
    out
}

/// 切翻译输出。**菜单和语音指令都走这里**，副作用只有一份：写配置 + 开了就去确保 LLM 边车。
/// 对话模式下只写配置（那里不翻译；切回输入法时再拉边车，见 `set_mode`）。
fn set_input_translate(t: config::InputTranslate) {
    if config::get().input_translate == t {
        return;
    }
    config::update(|c| c.input_translate = t);
    log::info!("输入法输出：{}（input_translate = {}）", match t.target() {
        None => "原文".to_string(),
        Some(x) => format!("翻译成 {}", x.as_str()),
    }, t.as_str());
    let cfg = config::get();
    if t.target().is_some() && cfg.talk_mode == config::TalkMode::InputMethod {
        talk::ensure_llm_async(&cfg);
    }
}

/// 指令表命中就执行，返回是否命中。
///
/// - `open_url` → 系统 `open`（**只允许 http/https/mailto**，在 `commands.rs` 里校验）
/// - `http_post` → `curl` POST 一个 JSON 到**用户自己配的** webhook（Notion / n8n / 自建）
/// - `builtin` → 本地动作（切语系/语气/模式、记一条到 kb）
///
/// ⚠️ **绝不执行 shell**：语音识别错一个字就变成在你机器上执行命令，而且没有撤销键。
/// 所以动作是一个**三种的封闭集合**，不是「随便配个命令」。
/// 一轮语音进来以后，指令表这条线自己的结论。
enum CommandTurn {
    /// 已经执行完了（或执行失败），这一轮不再往下走。
    Handled,
    /// 需要二次确认，问句已经念出去了。**这一轮不执行任何东西。**
    Asked,
    /// 跟指令表无关，交给后面的对话/上屏流程。
    NotMine,
}

/// 指令表这条线的入口：**先看是不是在回答上一个待确认**，再看是不是新指令。
///
/// 顺序是承重的：用户上一轮被问了「要发到 Notion 吗」，
/// 这一轮说「确认」——那句话要是先拿去查表，就可能被当成一条新指令。
fn run_command_turn(
    store: &store::Store,
    cfg: &config::Config,
    text: &str,
    content_hash: &str,
) -> CommandTurn {
    // 附着到 Agent24：执行与确认都归宿主（ADR-0008、B6/B8），走另一套规则。
    if host::attached() {
        return run_command_turn_attached(store, cfg, text, content_hash);
    }
    // ① 有待确认的动作吗？这一轮可能是在回答它
    if has_pending() {
        match commands::classify_confirmation(text) {
            commands::Reply::Confirm => {
                // 口令确认开着（现读）：文字「确认」不能代替口令，待确认留着（grok 复核）
                if passphrase_required_now() {
                    refuse_text_consent(cfg);
                    return CommandTurn::Handled;
                }
                let Some(pending) = take_pending() else {
                    return CommandTurn::NotMine;
                };
                log::info!("用户确认了「{}」", pending.hit.phrase);
                run_confirmed(store, cfg, pending);
                return CommandTurn::Handled;
            }
            commands::Reply::Cancel => {
                drop_pending("用户说了取消");
                println!("⛔ 已取消，没有发出去");
                return CommandTurn::Handled;
            }
            commands::Reply::Other => {
                // ⚠️ **别的话一律作废待确认**，然后把这一轮当正常输入/对话。
                // 「不吭声也算」是最危险的默认值：一个走神的「嗯」就能发出去。
                drop_pending("用户说了别的话，不是确认");
                println!("（刚才那条待确认已作废）");
            }
        }
    }

    // ② 新指令？
    match decide_command(store, text) {
        Decision::None => CommandTurn::NotMine,
        Decision::AskFirst(hit) => {
            let prompt = stash_pending(hit, content_hash, text, cfg);
            announce_pending(cfg, &prompt);
            // 口令确认开着：问句之后追加「请说口令确认」并自动开麦（关着什么都不做）
            ask_passphrase_and_listen(cfg);
            CommandTurn::Asked
        }
        Decision::RunNow(hit) => {
            let rest = hit.rest.clone();
            match execute_command(store, cfg, &hit, &rest, content_hash) {
                Ok(msg) => {
                    log::info!("指令执行完成：{msg}");
                    println!("⚡ {msg}");
                }
                // 失败**不挡上屏**：文字已经在剪贴板里了
                Err(e) => log::error!("指令执行失败（不影响上屏）: {e:#}"),
            }
            CommandTurn::Handled
        }
    }
}

/// 口令确认开关**此刻**开没开。所有「文字 / 按键同意 → 执行」的地方都现读它，
/// 不用松键时的快照：ASR 期间才打开开关，这一句「确认」也不能执行（grok 复核 #164）。
fn passphrase_required_now() -> bool {
    config::get().voiceprint_confirm
}

/// 拒绝一次文字同意：待确认原样留着，提示改说口令。
fn refuse_text_consent(cfg: &config::Config) {
    log::info!("口令确认开着：文字「确认」不能代替口令，不执行");
    println!("🔐 口令确认开着：说「确认」不算，请说口令确认（什么都没执行）");
    speak_notice(cfg, "请说口令确认");
}

/// 附着模式：确认归宿主（B8）。短按录音键 = 对那条待确认的 proposal 答「confirm」，
/// **AgentEar 自己不执行**——执行方只有宿主。返回是否消费了这次短按。
fn attached_keypress_confirm() -> bool {
    if !host::attached() {
        return false;
    }
    let Some(proposal) = host::take_awaiting_gen() else {
        return false;
    };
    log::info!("短按录音键 → 向宿主确认 proposal {}", proposal.event_id);
    if host::reply_to(&proposal, true, None) {
        println!("✔ 已确认（按键，交给 Agent24 执行）");
    } else {
        // #140 评审 L2：确认没送到就不能报「已确认」——宿主那边什么也不会执行。
        println!("⚠️ 确认没送达 Agent24（连接已重连或断开），这条指令不会执行，请重说一遍");
    }
    true
}

/// 附着模式下的指令轮次（ADR-0008：**AgentEar 只提出，执行归宿主**）。
///
/// - 有等宿主答复的 proposal：这一轮先判是不是在答复它——
///   确认 / 取消 → 发 `confirm_reply`，这一轮到此为止；
///   **别的话 → 发 `reject`**（作废，不偷偷执行），然后照常当新一轮处理；
/// - 命中指令：**无论哪种模式都发 `proposal`**（B6：输入法模式不发转写，但提案照发）；
///   - `builtin`（切语系 / 语气 / 模式、记一条）是本机可逆动作，ADR-0008 表里归
///     AgentEar，**照样在本地执行**——提案对宿主只是告知；
///   - 向外动作（`open_url` / `http_post`）**本地一律不执行**；要确认的记下 event_id
///     等宿主那边的答复。
fn run_command_turn_attached(
    store: &store::Store,
    cfg: &config::Config,
    text: &str,
    content_hash: &str,
) -> CommandTurn {
    // 口令确认开着（现读）：文字「确认」不能代替口令。不取走 proposal，宿主那边继续等（grok 复核）
    if passphrase_required_now()
        && host::has_awaiting()
        && commands::classify_confirmation(text) == commands::Reply::Confirm
    {
        refuse_text_consent(cfg);
        return CommandTurn::Handled;
    }
    if let Some(proposal) = host::take_awaiting_gen() {
        let judged = commands::classify_confirmation(text);
        let confirm = host::confirm_reply_for(Some(text));
        let delivered = host::reply_to(&proposal, confirm, Some(text));
        if !delivered && judged != commands::Reply::Other {
            // #140 评审 L2：答复没送到就不能报「已确认 / 已取消」。取消没送到也无害（宿主不会执行），但要如实说。
            println!("⚠️ 答复没送达 Agent24（连接已重连或断开），刚才那条指令不会执行");
            return CommandTurn::Handled;
        }
        match judged {
            commands::Reply::Confirm => {
                println!("✔ 已确认，交给 Agent24 执行");
                return CommandTurn::Handled;
            }
            commands::Reply::Cancel => {
                println!("⛔ 已取消（已告诉 Agent24）");
                return CommandTurn::Handled;
            }
            commands::Reply::Other => {
                println!("（刚才那条待确认已作废，已告诉 Agent24）");
            }
        }
    }
    let all = match commands::load(store.root()) {
        Ok(list) => list,
        Err(e) => {
            log::error!("读指令表失败，这一轮按普通对话处理: {e:#}");
            return CommandTurn::NotMine;
        }
    };
    let Some(hit) = commands::match_text(&all, text) else {
        return CommandTurn::NotMine;
    };
    // 翻译开关是 AgentEar 自己的输入法设置（本机、可逆、不涉及宿主）：本地执行，不发 proposal。
    if commands::translate_intent(&hit).is_some() {
        let rest = hit.rest.clone();
        match execute_command(store, cfg, &hit, &rest, content_hash) {
            Ok(msg) => println!("⚡ {msg}"),
            Err(e) => log::error!("本地指令执行失败: {e:#}"),
        }
        return CommandTurn::Handled;
    }
    let mut proposal = proposal_json(&all, text, store.root());
    // 给宿主看的路径不带用户名（A3 设计）。
    if let Some(p) = proposal["commands_path"].as_str() {
        proposal["commands_path"] = serde_json::Value::String(host::tilde_path(p));
    }
    let needs_confirm = proposal["needs_confirm"].as_bool().unwrap_or(false);
    let generation = host::generation();
    let event_id = host::emit("proposal", proposal);
    match (&hit.action, event_id) {
        (commands::Action::Builtin { .. }, _) => {
            let rest = hit.rest.clone();
            match execute_command(store, cfg, &hit, &rest, content_hash) {
                Ok(msg) => println!("⚡ {msg}"),
                Err(e) => log::error!("本地指令执行失败: {e:#}"),
            }
            CommandTurn::Handled
        }
        (_, Some(id)) if needs_confirm => {
            let ttl = Duration::from_secs(cfg.command_confirm_secs.max(5));
            host::await_confirm_in(id, ttl, generation);
            println!("❓ 已交给 Agent24 确认（{}）", hit.phrase);
            ask_passphrase_and_listen(cfg);
            CommandTurn::Asked
        }
        _ => {
            println!("→ 已交给 Agent24（{}）", hit.phrase);
            CommandTurn::Handled
        }
    }
}

/// 指令命中之后**要做什么**：立刻执行，还是先问一句。
enum Decision {
    /// 本地动作，或者用户已经确认过——直接干。
    RunNow(commands::Hit),
    /// 向外动作：**不执行**，把内容念给用户听，等第二次确认。
    AskFirst(commands::Hit),
    /// 没命中。
    None,
}

/// 只做「查表 + 判断要不要确认」，**不产生任何副作用**。
///
/// 拆出这一步是因为「确认」要跨轮次：命中的那个 `Hit` 得先存起来，
/// 等下一轮用户点头了再执行。把匹配和执行揉在一起就没法延迟执行。
fn decide_command(store: &store::Store, text: &str) -> Decision {
    let commands = match commands::load(store.root()) {
        Ok(list) => list,
        Err(e) => {
            log::error!("读指令表失败，这一轮按普通对话处理: {e:#}");
            return Decision::None;
        }
    };
    let Some(hit) = commands::match_text(&commands, text) else {
        return Decision::None;
    };
    let opt_in = commands
        .iter()
        .find(|c| c.phrase == hit.phrase)
        .map(|c| c.confirm)
        .unwrap_or(false);
    log::info!(
        "指令命中「{}」→ {:?}（槽位 {:?}，需确认 {}）",
        hit.phrase,
        hit.action,
        hit.rest,
        commands::needs_confirm(&hit.action, opt_in)
    );
    if commands::needs_confirm(&hit.action, opt_in) {
        Decision::AskFirst(hit)
    } else {
        Decision::RunNow(hit)
    }
}

// ------------------------------------------------- 待确认的向外动作
//
// **全局的**，因为确认要跨轮次：这一轮把内容念出来，下一轮用户才点头。
// 和 `talk::PLAYING` 一个道理——不为一次跨轮次的「等你确认」引入一整套
// 消息通道，一个互斥锁足够了。
//
// ⚠️ **只留一条**。挂两条待确认，用户说「确认」时我们会不知道他确认的是哪条，
// 而猜错的代价是**把错的东西发出去**。新的命中直接顶掉旧的（并把旧的作废记日志）。
static PENDING_CONFIRM: std::sync::Mutex<Option<commands::Pending>> =
    std::sync::Mutex::new(None);

/// 本地待确认的代数：每 `stash_pending` 一条 +1（在 `PENDING_CONFIRM` 锁里改）。
/// 声纹自动开麦靠它认「还是念问句时那一条」（grok 复核 High 4）。
static PENDING_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 此刻那条待确认的身份：附着时看宿主 proposal，独立模式看本地槽。都没有 → None。
fn current_pending_target() -> Option<voiceprint::automic::Target> {
    use voiceprint::automic::Target;
    if let Some(seq) = host::awaiting_seq() {
        return Some(Target::Host(seq));
    }
    let slot = PENDING_CONFIRM.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .filter(|p| p.is_fresh())
        .map(|_| Target::Local(PENDING_GEN.load(std::sync::atomic::Ordering::SeqCst)))
}

/// 存一条待确认，返回它的问句（调用方负责念/打印）。
fn stash_pending(
    hit: commands::Hit,
    content_hash: &str,
    text: &str,
    cfg: &config::Config,
) -> String {
    let ttl = std::time::Duration::from_secs(cfg.command_confirm_secs.max(5));
    // 问句由 `Pending` 自己生成：**念的和以后发的同源**，不给它们分叉的机会。
    let pending = commands::Pending::new(hit, content_hash.to_string(), text, ttl);
    let prompt = pending.prompt.clone();
    let mut slot = PENDING_CONFIRM.lock().unwrap_or_else(|e| e.into_inner());
    PENDING_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(old) = slot.replace(pending) {
        // 顶掉旧的要**说出来**：静默替换会让用户以为他确认的是上一条。
        log::warn!("上一条待确认（{}）被新的顶掉，已作废", old.hit.phrase);
    }
    tray::set_pending(true);
    prompt
}

/// 取一条**还没过期**的待确认。过期的当场丢掉——一个挂着的向外动作
/// 比没有更危险。
fn take_pending() -> Option<commands::Pending> {
    let mut slot = PENDING_CONFIRM.lock().unwrap_or_else(|e| e.into_inner());
    match slot.take() {
        Some(p) if p.is_fresh() => Some(p),
        Some(p) => {
            log::info!("待确认的「{}」已过期（没等到确认），作废", p.hit.phrase);
            tray::set_pending(false);
            None
        }
        None => None,
    }
}

/// 放弃待确认（用户说了别的话 / 说了取消）。
fn drop_pending(reason: &str) {
    let mut slot = PENDING_CONFIRM.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = slot.take() {
        log::info!("待确认的「{}」被丢弃：{reason}", p.hit.phrase);
    }
    tray::set_pending(false);
}

fn has_pending() -> bool {
    PENDING_CONFIRM
        .lock()
        .map(|s| s.as_ref().map(|p| p.is_fresh()).unwrap_or(false))
        .unwrap_or(false)
}

/// 把确认问句**念出来**（对话模式才有声音），并打印。
///
/// ⚠️ 念是这层的核心动作，不是日志：用户要确认的东西**必须先被告知**。
/// 输入法模式下没有声音，所以至少要落到 stdout 和日志里，别让它变成隐形状态。
fn announce_pending(cfg: &config::Config, prompt: &str) {
    log::info!("需要二次确认（{} 秒内有效）：{prompt}", cfg.command_confirm_secs);
    println!("❓ {prompt}");
    if cfg.talk_mode == config::TalkMode::Conversation {
        let engines = talk::Engines::from_config(cfg);
        if let Err(e) = talk::speak(&engines, prompt, cfg.talk_lang) {
            log::error!("确认问句没能念出来（不影响状态，待确认仍有效）: {e:#}");
        }
    }
}

/// 执行一个已确认的待确认动作。
fn run_confirmed(store: &store::Store, cfg: &config::Config, pending: commands::Pending) {
    tray::set_pending(false);
    // ⚠️ 用 `pending.text`——**就是刚才念给用户的那份正文**，不重新推导。
    match execute_command(store, cfg, &pending.hit, &pending.text, &pending.content_hash) {
        Ok(msg) => {
            log::info!("（已确认）指令执行完成：{msg}");
            println!("⚡ {msg}");
        }
        Err(e) => log::error!("（已确认）指令执行失败: {e:#}"),
    }
}

// ------------------------------------------------- 声纹口令接入守护进程（PR3）
//
// 定位：防混淆，不是安全认证（实测 VoxCPM 克隆声音能过声纹阈值）。
// 被截下的轮次不上屏、不进剪贴板/知识库/routes、不走指令表和对话；
// 日志只写 reason_code 与分数，不写转写原文与规则内容。

/// 念一句提示（声纹口令流程用）：先打印 + 记日志，再尽量用现有 TTS 念——
/// 没有 TTS / 合成失败就只打印和记日志，不挡流程。**播报单独开线程**，
/// 不能让 worker 主循环卡在播放上回不了读按键的地方（2026-09-20 那个真 bug）。
/// 菜单（tray）触发意图时也要念，所以是 `pub(crate)`。
pub(crate) fn speak_notice(cfg: &config::Config, text: &str) {
    println!("{text}");
    log::info!("声纹口令提示：{text}");
    // 测试里不出声：记到内存供断言
    #[cfg(test)]
    {
        let _ = cfg;
        test_seams::NOTICES.with(|n| n.borrow_mut().push(text.to_string()));
    }
    #[cfg(not(test))]
    {
        let engines = talk::Engines::from_config(cfg);
        let lang = cfg.talk_lang;
        let line = text.to_string();
        std::thread::spawn(move || speak_prompt(engines, &line, lang));
    }
}

/// 声纹提示念出来：先用配置的 TTS（默认 VoxCPM2 边车）；它不可用（边车没起）就依次换
/// MeloTTS（装了的话）和 macOS `say`。jason 2026-12-16 真机：VoxCPM2 边车没跑时
/// 「验证一次」的提示和结果全都没声音，看起来像没反应——其实验证照常做了。
#[cfg(not(test))]
fn speak_prompt(mut engines: talk::Engines, line: &str, lang: talk::TalkLang) {
    let mut fallbacks: Vec<std::sync::Arc<dyn talk::TtsEngine>> = Vec::new();
    if let Some(m) = melo::MeloTts::installed() {
        fallbacks.push(std::sync::Arc::new(m));
    }
    fallbacks.push(std::sync::Arc::new(talk::SayTts::new(30)));
    speak_with_fallbacks(&mut engines, fallbacks, |e| talk::speak(e, line, lang).map(|_| ()));
}

/// 先用 `engines` 现有的 TTS 念；失败就按顺序换 `fallbacks` 里的引擎再试，第一个成功就停。
/// 返回最后用上的引擎名（全失败返回 `None`）。
fn speak_with_fallbacks(
    engines: &mut talk::Engines,
    fallbacks: Vec<std::sync::Arc<dyn talk::TtsEngine>>,
    mut speak: impl FnMut(&talk::Engines) -> anyhow::Result<()>,
) -> Option<&'static str> {
    let first = match speak(engines) {
        Ok(()) => return Some(engines.tts.name()),
        Err(e) => e,
    };
    for tts in fallbacks {
        let name = tts.name();
        engines.tts = tts;
        match speak(engines) {
            Ok(()) => {
                log::info!("提示改用 {name} 念出（配置的 TTS 不可用：{first:#}）");
                return Some(name);
            }
            Err(e) => log::info!("提示用 {name} 也没念出来：{e:#}"),
        }
    }
    log::info!("提示没念出来（没有可用 TTS，已打印到日志）: {first:#}");
    None
}

/// 念一句提示，**念完**自动开麦（声纹三个场景：录入 / 验证一次 / 口令确认）。
///
/// 和 [`speak_notice`] 一样在独立线程里念，念完才投递开麦请求（`automic::prompt_then_post`），
/// worker 空闲时取走开麦——提示不会被录进去。念的过程中用户按了录音键（`stop_playback`
/// 掐掉了提示）= 用户自己接管，**不再**投递，免得他这段说完又被自动开一次麦。
/// 没有 TTS 时只打印，照样开麦。
pub(crate) fn speak_then_listen(cfg: &config::Config, text: &str, purpose: voiceprint::automic::Purpose) {
    println!("{text}");
    log::info!("声纹口令提示：{text}（念完自动开麦）");
    #[cfg(test)]
    {
        let _ = cfg;
        let line = text.to_string();
        voiceprint::automic::prompt_then_post(
            || {
                test_seams::NOTICES.with(|n| n.borrow_mut().push(line));
                true
            },
            purpose,
        );
    }
    #[cfg(not(test))]
    {
        let engines = talk::Engines::from_config(cfg);
        let lang = cfg.talk_lang;
        let line = text.to_string();
        std::thread::spawn(move || {
            voiceprint::automic::prompt_then_post(
                || {
                    let epoch = talk::stop_epoch();
                    speak_prompt(engines, &line, lang);
                    let untouched = talk::stop_epoch() == epoch;
                    if !untouched {
                        log::info!("提示被按键打断：用户自己在说，不再自动开麦");
                    }
                    untouched
                },
                purpose,
            );
        });
    }
}

/// 向外动作进入待确认、口令确认开着：念「请说口令确认」并自动开麦（本地待确认与宿主 proposal 共用）。
/// 开关关着什么都不做——别的场景行为一字节不变。
///
/// 请求带上**这一条**待确认的身份：念提示期间换成了另一条，就不开麦；录完口令时换了，就不确认。
fn ask_passphrase_and_listen(cfg: &config::Config) {
    if !passphrase_required_now() {
        return;
    }
    let Some(target) = current_pending_target() else {
        return;
    };
    speak_then_listen(cfg, "请说口令确认", voiceprint::automic::Purpose::Passphrase { target });
}

/// 自动开的麦没听到话（一直没开口 / 转写为空 / 转写失败）：按场景收尾。
///
/// - 录入：算这一段太短，重录（有次数上限）。
/// - 验证一次：结束这次验证（不留着意图，免得 5 分钟内的下一句正常口述被当成口令吞掉）。
/// - 口令确认：只结束这次自动录音，待确认照旧保留到过期，用户仍可按键再说。
fn auto_turn_unheard(cfg: &config::Config, done: voiceprint::automic::Done) {
    use voiceprint::automic::Purpose;
    match done.purpose {
        Purpose::Enroll { gen, retries } => retry_enroll_segment(cfg, gen, retries, "没听到说话"),
        Purpose::VerifyOnce { gen } => {
            let (kind, g) = voiceprint::session::current();
            if kind == voiceprint::session::IntentKind::VerifyOnce && g == gen {
                voiceprint::session::consume_verify_once(gen);
                speak_notice(cfg, "没听到说话，这次验证结束了");
            }
        }
        Purpose::Passphrase { .. } => {
            log::info!("自动录音没听到口令：待确认保留到过期");
            println!("（没听到口令；要确认请在过期前按录音键说口令）");
        }
    }
}

/// 录入的这一段不能用：没到重录上限就念提示并自动开麦重录这一段，到了就结束本次录入。
fn retry_enroll_segment(cfg: &config::Config, gen: u64, retries: u8, why: &str) {
    use voiceprint::automic::{ordinal_zh, Purpose, MAX_ENROLL_RETRIES};
    let Some(have) = voiceprint::session::enroll_count(gen) else {
        log::info!("声纹录入已经结束或过期，不再重录");
        return;
    };
    let next = retries.saturating_add(1);
    if next > MAX_ENROLL_RETRIES {
        log::info!("录入第 {} 段重录了 {MAX_ENROLL_RETRIES} 次仍不够，结束本次录入", have + 1);
        voiceprint::session::clear_intent_if(gen);
        speak_notice(cfg, &format!("{why}，这次录入先结束，要录请在菜单里重新点「录入声纹」"));
        return;
    }
    speak_then_listen(
        cfg,
        &format!("{why}，请再说一遍第{}段", ordinal_zh(have + 1)),
        Purpose::Enroll { gen, retries: next },
    );
}

/// 松键那一刻的口令门快照（#164 评审 B1 / B2.1）。
///
/// 待确认两边都看：本地槽（独立模式）**和**宿主那边的 proposal——只看一边，
/// 另一边的待确认就会被短按 / 「确认」放行。
fn gate_snapshot() -> voiceprint::session::GateSnapshot {
    let (intent, intent_gen) = voiceprint::session::current();
    voiceprint::session::GateSnapshot {
        confirm_on: config::get().voiceprint_confirm,
        local_pending: has_pending(),
        host_awaiting: host::has_awaiting(),
        intent,
        intent_gen,
    }
}

/// 松键时的口令门快照：现拍一张，与按下时那张取并集。
fn release_gate(at_press: voiceprint::session::GateSnapshot) -> voiceprint::session::GateSnapshot {
    at_press.union(gate_snapshot())
}

/// 口令门 / 声纹意图的路由与处理。返回 true = 这一轮被截下（调用方到此为止，
/// **不上屏、不进剪贴板、不落库、不纠错、不发宿主**）。
///
/// 路由完全按松键时的快照（`gate`）定：之后待确认或意图过期，也照样截下。
fn voiceprint_gate(
    store: &store::Store,
    gate: &voiceprint::session::GateSnapshot,
    wav_path: &std::path::Path,
    text: &str,
    auto: Option<&voiceprint::automic::Done>,
) -> bool {
    use voiceprint::session::Route;
    let is_cancel = voiceprint::session::is_gate_cancel(text);
    let route = voiceprint::session::route_turn(
        gate.intent,
        gate.confirm_on,
        gate.any_pending(),
        is_cancel,
    );
    if route == Route::PassThrough {
        return false;
    }
    let cfg = config::get();
    match route {
        Route::PassThrough => unreachable!(),
        Route::EnrollSample => handle_enroll_sample(&cfg, wav_path, gate.intent_gen, auto),
        Route::VerifyOnce => {
            let outcome = run_voiceprint_verify(&cfg, wav_path, text);
            speak_notice(&cfg, &outcome.user_message());
            voiceprint::session::consume_verify_once(gate.intent_gen);
        }
        Route::PassphraseGate { is_cancel } => {
            // 自动开麦录的口令：只答复念问句时那一条（grok 复核 High 4）
            let target = auto.and_then(|d| match d.purpose {
                voiceprint::automic::Purpose::Passphrase { target } => Some(target),
                _ => None,
            });
            handle_passphrase_gate(store, &cfg, gate, wav_path, text, is_cancel, target)
        }
    }
    true
}

/// 加载声纹模型做打分器；没装返回 None（调用方用占位 scorer，verify 先报 model_missing）。
/// 和 CLI `--voiceprint-*` 那条路同一套加载写法。
fn voiceprint_embedder() -> Result<Option<voiceprint::embed::Embedder>> {
    if !voiceprint::model::is_installed() {
        return Ok(None);
    }
    let p = voiceprint::model::model_path().context("数据目录未初始化")?;
    Ok(Some(voiceprint::embed::Embedder::load(&p)?))
}

/// 跑一次完整验证（守护进程版）：不给转写就拿这一轮的；判定器按配置组装，
/// mock 引擎 / 边车没起时用 ErrorJudge 顶位，让 verify 走 judge_unavailable 而不是静默放行。
fn run_voiceprint_verify(
    cfg: &config::Config,
    wav_path: &std::path::Path,
    transcript: &str,
) -> voiceprint::verify::Outcome {
    // 测试接缝（#164 评审 B3）：CI 没有声纹模型也没有判定边车，用假验证器顶上，
    // 才能测「口令门的接线」本身（失败不执行、通过恰好执行一次……）。
    #[cfg(test)]
    if let Some(o) = test_seams::fake_verify(transcript) {
        return o;
    }
    let samples = match voiceprint::wav::read_wav_16k(wav_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!("读口令录音失败: {e:#}");
            return voiceprint::verify::Outcome::TooShort;
        }
    };
    let data_root = match data_root() {
        Ok(d) => d,
        Err(e) => {
            log::error!("取数据目录失败: {e:#}");
            return voiceprint::verify::Outcome::ModelMissing;
        }
    };
    let scorer: Box<dyn voiceprint::verify::VoiceScorer> = match voiceprint_embedder() {
        Ok(Some(e)) => Box::new(e),
        Ok(None) => Box::new(voiceprint::verify::UnavailableScorer),
        Err(e) => {
            log::error!("加载声纹模型失败: {e:#}");
            Box::new(voiceprint::verify::UnavailableScorer)
        }
    };
    let judge: Box<dyn voiceprint::rule::RuleJudge> =
        match voiceprint::rule::LlmJudge::from_config(cfg) {
            Ok(j) => Box::new(j),
            Err(e) => Box::new(voiceprint::rule::ErrorJudge(format!("{e:#}"))),
        };
    voiceprint::verify::verify(cfg, &data_root, scorer.as_ref(), judge.as_ref(), &samples, transcript)
}

/// 意图 = 录入声纹：把这一轮 raw wav 收进**第 `gen` 代**录入的样本；太短不计数，
/// 够 3 段就 enroll + save。这一轮已被路由截下，不会上屏。
///
/// `auto` = 这一段是自动开的麦：带着端点检测量出的有效语音时长与这一段已重录的次数。
/// 太短 / 没录上都念提示并**自动开麦重录这一段**（最多 [`voiceprint::automic::MAX_ENROLL_RETRIES`] 次）。
fn handle_enroll_sample(
    cfg: &config::Config,
    wav_path: &std::path::Path,
    gen: u64,
    auto: Option<&voiceprint::automic::Done>,
) {
    use voiceprint::automic::{ordinal_zh, Purpose, MIN_ENROLL_SPEECH_SECS};
    let retries = match auto.map(|d| d.purpose) {
        Some(Purpose::Enroll { gen: g, retries }) if g == gen => retries,
        _ => 0,
    };
    // 录入样本最短 1.5 s：太短算不出稳定向量，白攒一段噪声进平均
    let samples = match voiceprint::wav::read_wav_16k(wav_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!("读录入样本失败: {e:#}");
            retry_enroll_segment(cfg, gen, retries, "这段没录上");
            return;
        }
    };
    // 自动开的麦整段里有前后静音，所以看端点检测量出的有效语音；按键开的照旧看整段长度
    let too_short = (samples.len() as f32) < 1.5 * voiceprint::wav::TARGET_RATE as f32
        || auto.is_some_and(|d| d.speech_secs < MIN_ENROLL_SPEECH_SECS);
    if too_short {
        retry_enroll_segment(cfg, gen, retries, "这句太短");
        return;
    }
    // 松键时在录、处理时已经过期 / 被删 / 被重开：这一段不收（照样截下，不上屏）
    let Some(count) = voiceprint::session::push_sample(gen, samples) else {
        log::info!("声纹录入已经结束或过期，这一段不收");
        speak_notice(cfg, "录入已经结束了，要录请在菜单里重新点「录入声纹」");
        return;
    };
    let need = voiceprint::profile::MIN_SAMPLES;
    if count < need {
        speak_then_listen(
            cfg,
            &format!("第{}段，请说话", ordinal_zh(count + 1)),
            Purpose::Enroll { gen, retries: 0 },
        );
        return;
    }
    // 够段数：enroll + 落盘，然后清掉意图（take_collected 只取这一代）
    let Some(collected) = voiceprint::session::take_collected(gen) else {
        return;
    };
    let data_root = match data_root() {
        Ok(d) => d,
        Err(e) => {
            log::error!("取数据目录失败: {e:#}");
            speak_notice(cfg, "声纹没录上，看日志里的原因");
            return;
        }
    };
    let embedder = match voiceprint_embedder() {
        Ok(Some(e)) => e,
        _ => {
            // 菜单入口在设置意图前会先确保模型装好；到这里还没有就是被删了
            log::warn!("录入时声纹模型不在，取消本次录入");
            speak_notice(cfg, "声纹模型还没下载，先在菜单里点「录入声纹」重下");
            return;
        }
    };
    finalize_enroll(cfg, &data_root, &embedder, gen, &collected);
}

/// 够段数之后：算向量 → 平均 → **核对这一代录入没被删除作废** → 落盘。
///
/// 落盘走 `session::commit_enroll`（grok 复核 #164）：算向量要一会儿，期间用户点了「删除声纹」，
/// 这次录入就作废，不许把刚删掉的 `profile.json` 写回去。打分器用 trait，测试可换假的。
fn finalize_enroll(
    cfg: &config::Config,
    data_root: &std::path::Path,
    scorer: &dyn voiceprint::verify::VoiceScorer,
    gen: u64,
    collected: &[Vec<f32>],
) {
    let profile = collected
        .iter()
        .enumerate()
        .map(|(i, s)| {
            scorer
                .embed(s)
                .with_context(|| format!("第 {} 段录音算不了声纹（太短或噪声太大），重录这一段", i + 1))
        })
        .collect::<Result<Vec<_>>>()
        .and_then(|embs| voiceprint::profile::enroll_from_embeddings(&embs));
    let profile = match profile {
        Ok(p) => p,
        Err(e) => {
            log::error!("声纹录入失败: {e:#}");
            speak_notice(cfg, "声纹没录上，看日志里的原因，可以重录");
            return;
        }
    };
    match voiceprint::session::commit_enroll(gen, || voiceprint::profile::save(data_root, &profile)) {
        None => {
            log::info!("录入过程中声纹被删除，这次录入作废，不写档案");
            speak_notice(cfg, "声纹已删除，这次录入作废");
        }
        Some(Ok(())) => {
            log::info!("声纹已录入 {} 段", profile.samples);
            speak_notice(cfg, "声纹已录入");
        }
        Some(Err(e)) => {
            log::error!("声纹录入失败: {e:#}");
            speak_notice(cfg, "声纹没录上，看日志里的原因，可以重录");
        }
    }
}

/// 口令门（松键时 `voiceprint_confirm` 开着且有待确认）：这一轮当口令，**不上屏**。
///
/// **只答复松键时那一边的待确认**（#164 评审 B1 反向情形）：给宿主 proposal 说的口令
/// 绝不拿去确认本地槽里的动作，反之亦然——验证期间连接断了 / 刚附着上，都不串。
///
/// - 是取消句 → 走原取消逻辑（本地 drop_pending；宿主发 reject），
///   取消句同样不上屏，也不把 spoken text 转发给宿主（口令内容不外泄）。
/// - 待确认在转写期间已经过期 → 照样截下，不验证（不白占防重放表），提示已过期。
/// - 否则跑 verify：通过 → 本地 `run_confirmed` / 宿主发 confirm；
///   不通过 → 念 `user_message()`，**待确认保留**（过期前还能再试）。
///   模型/档案/规则缺失同样只是念提示 + 保留待确认，不退回「说确认」——
///   开关开着就要求口令，退回去等于开关没用。
fn handle_passphrase_gate(
    store: &store::Store,
    cfg: &config::Config,
    gate: &voiceprint::session::GateSnapshot,
    wav_path: &std::path::Path,
    text: &str,
    is_cancel: bool,
    target: Option<voiceprint::automic::Target>,
) {
    // 自动开麦录的这句是冲着某一条待确认去的：那一条已经不在 / 换成了别的，就什么都不做
    let swapped = || target.is_some_and(|t| current_pending_target() != Some(t));
    if swapped() {
        log::info!("口令录完时待确认已经换了一条 → 截下、不验证、不执行、不取消");
        speak_notice(cfg, "刚才那条已经换了，这次什么都没执行");
        return;
    }
    // 松键时是哪一边在等。两边同时有不该发生（附着时本地槽会被清掉）；真出现就只认宿主那边，
    // 本地那条不碰——宁可让它过期，也不让一句口令确认两件事。
    let for_host = gate.host_awaiting;
    let still_pending = if for_host { host::has_awaiting() } else { has_pending() };
    if is_cancel {
        if for_host {
            match host::take_awaiting_gen() {
                // 文本不转发：这是取消口令的那句话，不该进宿主
                Some(proposal) if host::attached() => {
                    if host::reply_to(&proposal, false, None) {
                        println!("⛔ 已取消（已告诉 Agent24）");
                    } else {
                        println!("⚠️ 答复没送达 Agent24，刚才那条指令不会执行");
                    }
                }
                _ => println!("⛔ Agent24 那条待确认已经不在了，什么都没执行"),
            }
        } else {
            drop_pending("用户说了取消（口令确认开着）");
            println!("⛔ 已取消，没有发出去");
        }
        return;
    }
    if !still_pending {
        log::info!("口令这一轮转写完时待确认已经过期 → 截下、不验证、不执行");
        speak_notice(cfg, "刚才那条已经过期了，什么都没执行，要做请重说一遍");
        return;
    }
    let outcome = run_voiceprint_verify(cfg, wav_path, text);
    // verify 内部已按 reason_code + 分数写了日志；这里只播报用户文案
    if !outcome.passed() {
        // 不通过（含 NoProfile/NoRule/ModelMissing）：念提示，待确认保留
        speak_notice(cfg, &outcome.user_message());
        return;
    }
    // 验证要一会儿：期间待确认被换掉了，这句口令不拿去确认新的那条
    if swapped() {
        log::info!("口令通过，但验证期间待确认换了一条 → 不执行");
        speak_notice(cfg, "刚才那条已经换了，这次什么都没执行");
        return;
    }
    if for_host {
        match host::take_awaiting_gen() {
            // 口令原文不转发给宿主，只送 confirm 信号
            Some(proposal) if host::attached() => {
                if host::reply_to(&proposal, true, None) {
                    println!("✔ 已确认，交给 Agent24 执行");
                } else {
                    println!("⚠️ 确认没送达 Agent24，这条指令不会执行，请重说一遍");
                }
            }
            _ => speak_notice(cfg, "和 Agent24 的连接断了，这条指令没有执行"),
        }
    } else if host::attached() {
        // 验证期间刚附着上：本地槽已随附着作废，确认归宿主，本地不执行
        log::info!("口令通过，但验证期间附着了 Agent24 → 本地待确认已作废，不执行");
        drop_pending("验证期间附着了 Agent24");
    } else if let Some(pending) = take_pending() {
        log::info!("口令通过 → 确认「{}」", pending.hit.phrase);
        run_confirmed(store, cfg, pending);
    } else {
        speak_notice(cfg, "刚才那条已经过期了，什么都没执行，要做请重说一遍");
    }
}

/// 测试接缝：假验证器、提示与剪贴板记到内存（#164 评审 B3）。都是线程局部的——
/// 测试直接在本线程里调 `finish_recorded`，互不串。
#[cfg(test)]
mod test_seams {
    use crate::voiceprint::verify::Outcome;
    use std::cell::RefCell;

    type FakeVerify = Box<dyn FnMut(&str) -> Outcome>;

    thread_local! {
        pub static VERIFY: RefCell<Option<FakeVerify>> = const { RefCell::new(None) };
        pub static NOTICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        pub static CLIPBOARD: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        pub static CORRECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub fn fake_verify(transcript: &str) -> Option<Outcome> {
        // 先取出来再调：假验证器里可能要模拟「验证期间用户点了菜单」之类的副作用
        let mut f = VERIFY.with(|v| v.borrow_mut().take())?;
        let o = f(transcript);
        VERIFY.with(|v| *v.borrow_mut() = Some(f));
        Some(o)
    }

    pub fn set_verify(f: impl FnMut(&str) -> Outcome + 'static) {
        VERIFY.with(|v| *v.borrow_mut() = Some(Box::new(f)));
    }

    pub fn reset() {
        VERIFY.with(|v| *v.borrow_mut() = None);
        NOTICES.with(|n| n.borrow_mut().clear());
        CLIPBOARD.with(|c| c.borrow_mut().clear());
        CORRECTIONS.with(|c| c.set(0));
    }

    pub fn corrections() -> usize {
        CORRECTIONS.with(|c| c.get())
    }

    pub fn notices() -> Vec<String> {
        NOTICES.with(|n| n.borrow().clone())
    }

    pub fn clipboard() -> Vec<String> {
        CLIPBOARD.with(|c| c.borrow().clone())
    }
}

/// 执行一个已经命中的动作。**这是唯一有副作用的地方。**
fn execute_command(
    store: &store::Store,
    cfg: &config::Config,
    hit: &commands::Hit,
    text: &str,
    content_hash: &str,
) -> Result<String> {
    let outcome: Result<String> = match &hit.action {
        // 这些分支原样保留（见下），此处只加注释：内容已在上面查过表

        commands::Action::OpenUrl { url } => {
            let target = commands::fill(url, &hit.rest, text);
            // ⚠️ **`spawn()` 成功 ≠ 这条 URL 交出去了。** `spawn()` 只说明
            // `/usr/bin/open` 这个进程起来了。`open` 很快就返回（它只是把请求
            // 交给 LaunchServices），所以等一下退出码是值得的。
            //
            // ⚠️ **但退出码的语义要说准**：它表示「有没有把 URL 交出去」，
            // **不表示那个网页能打开**。实测：`open https://不存在的域名.invalid`
            // 退出码是 **0** —— 浏览器照常打开，然后自己显示错误页。
            // 所以这里能抓到的是「没有应用处理这个 scheme」之类的失败，
            // **不要把它宣传成「验证了链接可达」**。
            let out = std::process::Command::new("/usr/bin/open")
                .arg(&target)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .output()
                .map_err(|e| anyhow::anyhow!("打开 URL 失败: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                let err = err.trim();
                anyhow::bail!("打开失败（open 退出码 {:?}）：{err}", out.status.code());
            }
            Ok(format!("已打开 {target}"))
        }
        commands::Action::HttpPost { url, body } => {
            let target = commands::fill(url, &hit.rest, text);
            let payload = commands::fill(body, &hit.rest, text);
            let payload = if payload.trim().is_empty() {
                serde_json::json!({ "text": text, "rest": hit.rest }).to_string()
            } else {
                payload
            };
            // ⚠️ 这里原来有两处「报喜不报忧」，都是用户那句「你别骗我」的落点：
            // ① `stdout(Stdio::null())` —— **把对方的响应体丢了**，
            //    而 Notion 这类服务写入成功后回的正是新页面的 URL；
            //    用户问「写哪了、网址给我」时，我们手里根本没有那个答案。
            // ② `let _ = child.wait();` —— **不看退出码**，于是 HTTP 500 /
            //    401（token 过期）也照样报「已发送到 …」。没写进去却说写进去了，
            //    比失败更糟：用户会以为事情成了。
            let mut child = std::process::Command::new("/usr/bin/curl")
                // ⚠️ **`--fail-with-body` 而不是 `-f`**：`-f` 在 HTTP 出错时
                // **一个字都不输出**，于是服务端最有用的一句话被吞掉了——
                // 而那句话往往正是「哪里配错了」：
                // Notion 回 `{"message":"API token is invalid"}` /
                // `{"message":"Could not find database"}`。
                // 没有它，用户只能看到 `curl: (22) ... error: 401`，
                // 然后来问我们「为什么写不进去」。
                // （macOS 自带的 curl 8.7.1 支持，7.76+ 就有。）
                .arg("--fail-with-body")
                .arg("-sS")
                .arg("--max-time")
                .arg(cfg.talk_timeout_secs.to_string())
                .arg("-X")
                .arg("POST")
                .arg("-H")
                .arg("Content-Type: application/json")
                .arg("--data-binary")
                .arg("@-")
                .arg(&target)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| anyhow::anyhow!("webhook 调用失败: {e}"))?;
            {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(payload.as_bytes());
                }
            }
            let out = child
                .wait_with_output()
                .map_err(|e| anyhow::anyhow!("等待 webhook 返回失败: {e}"))?;
            let body = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                let err = err.trim();
                // 把响应体也带上：很多服务把错误原因放在 body 里而不是 stderr
                let detail = if body.is_empty() {
                    err.to_string()
                } else {
                    format!("{err} / {body}")
                };
                // curl 用 `-f` 时 HTTP 错误会以非零退出，这里就是它抓到的
                anyhow::bail!("没写进去（curl 退出码 {:?}）：{detail}", out.status.code());
            }
            log::info!("webhook 返回（{} 字节）：{body}", body.len());
            // **回执要给用户看**：优先 URL / id，其次正文截断
            match commands::summarize_response(&body) {
                Some(receipt) => Ok(format!("已发送到 {target}；返回：{receipt}")),
                None => Ok(format!("已发送到 {target}（对方没有返回内容）")),
            }
        }
        commands::Action::Builtin { name, value } => match commands::BuiltinAction::parse(name) {
            Ok(commands::BuiltinAction::Style) => {
                let v = value.clone().unwrap_or_default();
                config::update(|c| c.tts_style = v.clone());
                crate::dialect_llm::reconcile_async();
                Ok(format!("语系已切到 {v}"))
            }
            Ok(commands::BuiltinAction::Tone) => {
                let v = value.clone().unwrap_or_default();
                config::update(|c| c.tts_tone = v.clone());
                Ok(format!("语气已切到 {v}"))
            }
            Ok(commands::BuiltinAction::Mode) => {
                let v = value.clone().unwrap_or_default();
                match v.as_str() {
                    "conversation" => set_mode(config::TalkMode::Conversation),
                    "input_method" => set_mode(config::TalkMode::InputMethod),
                    other => log::error!("内置动作 mode 的值不认识: {other:?}"),
                }
                Ok(format!("模式已切到 {v}"))
            }
            Ok(commands::BuiltinAction::Note) => {
                // 记一条到 kb/：**复用现成的 routes → kb 投递链路**，不另造文件写入。
                // hash 用「这一段录音的 hash + 后缀」：指令笔记是**派生记录**，
                // 直接复用原 hash 会覆盖普通流程刚写的那条 routes。
                let route = route::Route::new(
                    format!("{content_hash}-cmd"),
                    label::Label::Note,
                    label::Source::Explicit,
                    text,
                );
                match store.write_route(&route) {
                    Ok(_) => {
                        let sink = kb::FileSink::new(store.root(), cfg.kb_root(store.root()));
                        let ix = index::Index::open(store.root()).ok();
                        deliver::attempt(store, &sink, &route, ix.as_ref());
                        Ok("已记一条到知识库".to_string())
                    }
                    Err(e) => Err(anyhow::anyhow!("写 routes 失败: {e:#}")),
                }
            }
            Ok(commands::BuiltinAction::Translate) => {
                // 正常路径里「翻译成X：……」在上屏前就处理掉了（`deliver_text`），
                // 走到这里的只有 `--run-command` 与附着模式：
                // 持续开关照常改配置；带槽位的一次性翻译只打印+进剪贴板（不上屏）。
                match commands::translate_intent(hit) {
                    Some(commands::TranslateIntent::Off) => {
                        set_input_translate(config::InputTranslate::Off);
                        Ok("输入法输出：原文".to_string())
                    }
                    Some(commands::TranslateIntent::On) => {
                        let cur = config::get().input_translate;
                        let to = if cur == config::InputTranslate::Off { config::InputTranslate::En } else { cur };
                        set_input_translate(to);
                        Ok(format!("输入法输出：翻译成 {}", to.as_str()))
                    }
                    Some(commands::TranslateIntent::Persist(t)) => {
                        let to = match t {
                            translate::Target::En => config::InputTranslate::En,
                            translate::Target::Zh => config::InputTranslate::Zh,
                            translate::Target::Th => config::InputTranslate::Th,
                        };
                        set_input_translate(to);
                        Ok(format!("输入法输出：翻译成 {}", t.as_str()))
                    }
                    Some(commands::TranslateIntent::Once(t, slot)) => {
                        let (out, tr) = translate::text_to_deliver(cfg, &slot, t);
                        copy_to_clipboard(&out)?;
                        Ok(match tr {
                            Some(_) => format!("译文已进剪贴板：{out}"),
                            None => format!("翻译没成，原文已进剪贴板：{out}"),
                        })
                    }
                    None => Err(anyhow::anyhow!("translate 指令的值不合法")),
                }
            }
            Err(e) => Err(e),
        },
    };
    outcome
}

/// 切模式。**按键和菜单都走这里**，副作用只有一份实现。
///
/// 三件事缺一不可：
/// 1. 写配置（下次启动还是这个模式）
/// 2. 离开对话模式时**掐掉正在播的回答**——否则留下一段没人管的音频
/// 3. 进对话模式时**去把边车弄起来**（连接优先、拉起兜底）
fn set_mode(mode: config::TalkMode) {
    if config::get().talk_mode == mode {
        return; // 已经是这个模式：不要有副作用（尤其别把正在播的掐了）
    }
    config::update(|c| c.talk_mode = mode);
    log::info!(
        "模式：{}（talk_mode = {}）",
        match mode {
            config::TalkMode::InputMethod => "输入法（只上屏，不出声）",
            config::TalkMode::Conversation => "对话（说一句答一句）",
        },
        mode.as_str()
    );
    match mode {
        config::TalkMode::InputMethod => {
            if talk::stop_playback() {
                log::info!("已切回输入法模式，掐掉正在播放的回答");
            }
            // 翻译开着、却一直在对话模式里：此刻才轮到输入法模式需要 LLM。
            if config::get().input_translate.target().is_some() {
                talk::ensure_llm_async(&config::get());
            }
        }
        config::TalkMode::Conversation => {
            // 切进对话 = 这一轮（或下一轮）要说出来，会话必须就位
            ensure_session_listening(config::get().talk_lang);
            // 异步：90 秒的就绪等待放主线程上，菜单栏会一分半不响应。
            talk::ensure_sidecars_async(&config::get());
        }
    }
}

/// 通话会话状态机（`src/session.rs`）。
///
/// **只在 `talk_enabled` 时创建**：没打通话就不该有「轮次」这个概念，
/// 否则每次普通录音都会推进一个没人看的相。
///
/// 为什么是全局而不是 `State` 的一个字段：录音键在主线程处理，而
/// 一轮的推进（转写 → LLM → 播放）在工作线程的 `finish` 里。
/// 和 `talk::PLAYING` / `tray` 用同一个套路——**跨线程共享的是一个
/// 「现在到哪一相」的事实，不是一套消息通道**。
static TALK_SESSION: std::sync::Mutex<Option<session::Session>> = std::sync::Mutex::new(None);

/// 通话开着的时候，对当前会话做一件事。
fn with_session<R>(f: impl FnOnce(&mut session::Session) -> R) -> Option<R> {
    let mut slot = TALK_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_mut().map(f)
}

fn open_session(lang: talk::TalkLang) {
    let mut slot = TALK_SESSION.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(session::Session::new(lang));
}

/// 保证会话存在，**并且把相位推到 Listening**（本轮的起点）。
///
/// ⚠️ 这一步不是可有可无的：会话可能①压根不存在（启动时是输入法模式，
/// 用户中途双击/点菜单切到对话），②存在但停在上轮的 `Idle`。
/// 这两种情况下直接走 `finish_listening` 会被状态机按非法转移拒掉，
/// **而且只写 warning**——统计出来就是自相矛盾的「0 轮」，
/// 而声音照样出得来（`--talk-turn` 当初就栽在这上面）。
///
/// 相位已经在 `Listening` 时 `begin_turn` 会报错，**那是正常的**（重复按下），
/// 所以这里吞掉返回值。
fn ensure_session_listening(lang: talk::TalkLang) {
    if with_session(|_| ()).is_none() {
        open_session(lang);
    }
    let _ = with_session(|s| s.begin_turn());
}

/// 把一句话交给 LLM，把回答念出来。**通话形态的收尾动作。**
///
/// 任何一步失败都只记日志：文字已经上屏了，用户这一轮不算白说。
/// 但**不许静默**——边车没起时日志里必须能看出是「谁没起」，
/// 否则用户只会觉得「按了没反应」。
/// 把假宿主收到的事件与模型请求逐行打出来（JSON Lines），给人看、也给脚本 grep。
/// 命令行 `--host` 附着到的宿主（`--talk-turn` / `--run-command` 用）。
enum CliHost {
    None,
    Fake(std::sync::Arc<host::FakeHost>),
    /// 真实 Agent24（A3 附着）。一次性连接：不起守护、不重连。
    A3(std::sync::Arc<a3::Conn>),
}

impl CliHost {
    /// 一轮跑完：打印/收尾并断开。
    fn finish(&self) {
        match self {
            CliHost::None => {}
            CliHost::Fake(f) => print_fake_host_events(f),
            CliHost::A3(conn) => {
                // 宿主可能在这一轮里下发了 speak（排在回答之后播）：命令行别在它播完前就退出，
                // 否则 speech 只报了 started、永远等不到 completed。上限 60 s。
                //
                // **仅供测试**：`AGENTEAR_A3_LINGER_SECS=<n>`（≤120）让连接在这一轮跑完后
                // 再保持 n 秒，好让端到端脚本从宿主外部 `POST …/commands/speak` 送进来
                // （`scripts/e2e-agent24.sh`）。不设 = 0，行为与原来完全相同。
                let linger = Duration::from_secs(a3_linger_secs());
                let t0 = Instant::now();
                while t0.elapsed() < linger + Duration::from_secs(60) {
                    let busy = {
                        let c = host::center().lock().unwrap_or_else(|p| p.into_inner());
                        c.playing().is_some() || c.queue_len() > 0
                    };
                    if !busy && t0.elapsed() >= linger {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let drained = host::flush(Duration::from_secs(15));
                println!(
                    "\n== 已向 Agent24 投递事件{}；丢弃的无主响应帧 {} ==",
                    if drained { "（队列已清空）" } else { "（⚠️ 还有事件没投递完）" },
                    conn.stray.load(std::sync::atomic::Ordering::Relaxed)
                );
                conn.close();
                host::detach(&config::get());
            }
        }
    }
}

/// `AGENTEAR_A3_LINGER_SECS`（仅供测试）：`--host a3` 一轮跑完后连接多保持几秒。
/// 非法值与未设置都当 0；上限 120 s，免得写错成一个很大的数把命令行挂住。
fn a3_linger_secs() -> u64 {
    parse_linger(std::env::var("AGENTEAR_A3_LINGER_SECS").ok().as_deref())
}

fn parse_linger(v: Option<&str>) -> u64 {
    v.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0).min(120)
}

/// 解析 `--host fake|a3`。
///
/// `a3` 默认读配对好的凭据（config 的 socket + `<数据目录>/agent24/token`）。
/// **仅供测试**的覆盖参数：`--a3-socket <path>` 与 `--a3-token-file <file>`——
/// 让假内核 / 联调环境不必动用户已配对的凭据。
fn attach_cli_host(args: &[String]) -> anyhow::Result<CliHost> {
    match flag_value(args, "--host") {
        None => Ok(CliHost::None),
        Some("fake") => {
            let fake = std::sync::Arc::new(host::FakeHost::new());
            host::attach(fake.clone());
            Ok(CliHost::Fake(fake))
        }
        Some("a3") => {
            let creds = match (flag_value(args, "--a3-socket"), flag_value(args, "--a3-token-file")) {
                (Some(sock), Some(tf)) => a3::Creds {
                    socket: std::path::PathBuf::from(sock),
                    token: a3::read_token_file(std::path::Path::new(tf))?,
                    digest: a3::manifest_digest(),
                },
                (None, None) => a3_pair::current_creds(&data_root()?)
                    .ok_or_else(|| anyhow::anyhow!("还没和 Agent24 配对（设置里「连接 Agent24」），或用 --a3-socket/--a3-token-file 测试"))?,
                _ => anyhow::bail!("--a3-socket 与 --a3-token-file 要一起给"),
            };
            let conn = a3::connect_once(&creds)?;
            println!(
                "已附着到 Agent24（offer：{}）",
                conn.offer.provides.join(", ")
            );
            host::attach(std::sync::Arc::new(a3::A3Host { conn: conn.clone() }));
            Ok(CliHost::A3(conn))
        }
        Some(other) => anyhow::bail!("--host 只认 fake / a3，收到 {other}"),
    }
}

fn print_fake_host_events(fake: &host::FakeHost) {
    // 事件在后台线程里投递，打印前先等队列清空。
    if !host::flush(Duration::from_secs(5)) {
        println!("（还有事件没投递完，下面的列表可能不全）");
    }
    println!("\n== 假宿主收到的事件（agentear.event/1）==");
    for e in fake.events() {
        println!("{e}");
    }
    let reqs = fake.requests.lock().unwrap_or_else(|p| p.into_inner()).clone();
    println!("== 假宿主收到的模型请求（_a24/model/complete params）==");
    for r in reqs {
        println!("{r}");
    }
}

/// 这一轮转写的来历：附着时要随 `transcript` 事件一起报给宿主。
/// **只有文字的元数据**——raw 音频的 sha256 与 ASR 报的语种，没有音频本身。
#[derive(Clone, Default)]
struct TurnMeta {
    content_hash: Option<String>,
    asr_lang: Option<String>,
}

/// 附着时这一轮失败要报的错误码：宿主来的错误原样用它的 kind，
/// 其余按「是不是 TTS 的锅」分。独立模式下不会用到（不发事件）。
fn turn_error(e: &anyhow::Error) -> host::HostError {
    if let Some(h) = e.chain().find_map(|c| c.downcast_ref::<host::HostError>()) {
        return h.clone();
    }
    let msg = format!("{e:#}");
    let code = if msg.contains("TTS") { "tts_unavailable" } else { "internal" };
    host::HostError::new(code, msg, true)
}

/// 这一轮推理走哪条路（记进分段耗时）：附着时一律经宿主，否则看配置。
fn llm_via(cfg: &config::Config) -> &str {
    if host::attached() {
        if host::link().grants_assistant() {
            "agent24_assistant"
        } else {
            "agent24"
        }
    } else if cfg.talk_llm_engine == "mock" {
        "mock"
    } else {
        cfg.talk_llm_transport.as_str()
    }
}

fn answer_out_loud(cfg: &config::Config, heard: &str, lang: talk::TalkLang, meta: Option<&TurnMeta>) {
    // 附着时：这一轮开始了（宿主排队的播报等它说完再放，B7），并把转写报给宿主。
    // **只有对话模式会走到这里**——输入法模式不发转写（B6）。独立模式下这些都是空操作。
    host::set_turn_active(true);
    let turn_no = with_session(|s| s.turns().len() as u64 + 1);
    host::emit(
        "transcript",
        host::transcript_payload(
            heard,
            meta.and_then(|m| m.asr_lang.as_deref())
                .map(|l| host::bcp47(Some(l)))
                .unwrap_or(host::talk_lang_bcp47(lang)),
            meta.and_then(|m| m.content_hash.as_deref()),
        ),
    );
    host::emit("turn", host::turn_payload("thinking", turn_no));
    timings::set_via(llm_via(cfg));
    answer_out_loud_inner(cfg, heard, lang, turn_no);
    host::set_turn_active(false);
}

fn answer_out_loud_inner(cfg: &config::Config, heard: &str, lang: talk::TalkLang, turn_no: Option<u64>) {
    use crate::talk;
    // 会话可能还不存在：启动时是输入法模式、用户中途从菜单切到对话模式
    // 就是这种情况。**这里懒创建**，而不是要求菜单切换时必须成功创建——
    // 少一个「菜单点了但状态没建起来」的失败面。
    if with_session(|_| ()).is_none() {
        open_session(lang);
    }
    let engines = talk::Engines::from_config(cfg);

    // 每轮都按配置对齐一次会话语言：这是 jason 要的「过程中可以随时切」
    // 的生效点。会话自己会在不该切的时候（正在推理）拒绝，返回值记日志即可。
    if let Some(Err(e)) = with_session(|s| s.set_lang(lang)) {
        log::warn!("本轮不改通话语言: {e}");
    }
    // 录音结束 → 等结果
    if let Some(Err(e)) = with_session(|s| s.finish_listening()) {
        log::warn!("通话会话状态不对（{e}），这一轮按普通录音处理");
    }

    println!("🔊 通话（{} → {}）…", engines.llm.name(), engines.tts.name());
    // **边出边合成**：LLM 一出第一个句子就送去合成，合成一段播一段。
    // 引擎不支持流式时内部会自动退回整句路径（见 `answer_and_speak_streamed`），
    // 所以这里不必判断分支。
    //
    // ⚠️ 进 `Speaking` 相（`speaking_started`）必须发生在**第一段音频播出之前**：
    // 流式下这一刻全文还没生成完，但用户已经能按键打断了，
    // 而 `barge_in` 只在 `Speaking` 相才统计 `interrupted_playbacks`。
    let piped = talk::answer_and_speak_streamed(&engines, cfg, heard, lang, &mut || {
        // 转写为空时 `speaking_started` 不记轮次，与 `turn_ready` 一致。
        if let Some(Err(e)) = with_session(|s| s.speaking_started(heard)) {
            log::warn!("通话会话记录失败: {e}");
        }
        host::emit("turn", host::turn_payload("speaking", turn_no));
    });
    let (reply, played) = match piped {
        Ok(v) => v,
        Err(e) if e.is::<talk::Superseded>() => {
            // 用户在推理 / 合成期间已经按键开始下一句：这一轮没开播（没进 Speaking）。
            // 转写照样记一轮（没有回答），再把会话推到 Listening 给正在录的那一句。
            log::info!("{e}");
            let tm = timings::finish("interrupted");
            host::emit("turn", host::turn_payload_with_timings("idle", turn_no, tm.as_ref()));
            superseded_session_steps(heard);
            return;
        }
        Err(e) => {
            log::error!("通话没拿到回答（LLM 或 TTS 边车起了吗？）: {e:#}");
            println!("（这一轮没说出来，详见日志）");
            let err = turn_error(&e);
            host::emit("error", host::error_payload(&err, None));
            let tm = timings::finish("failed");
            host::emit("turn", host::turn_payload_with_timings("failed", turn_no, tm.as_ref()));
            // 原因是边车不可用时，用 `say` 念一句（带节流），别让用户以为「按了没反应」。
            // **宿主那边的错误（超时 / 无本地模型 / 隐私拒绝……）不念这一句**：
            // 那不是本机边车的问题，「语音服务没启动」会把用户引到错的地方；
            // 宿主已经收到 error 事件，由它展示。
            let from_host = e.chain().any(|c| c.downcast_ref::<host::HostError>().is_some());
            if !from_host {
                talk::notice_if_sidecars_down(cfg, lang);
            }
            // ⚠️ **转写照样记一轮**：用户说了什么是有价值的记录，
            // 不能因为边车挂了就当这一轮不存在（session.rs 的用例钉住这条）。
            // 记完再把相标成 Failed——通话本身还活着，下一轮照常能开。
            //
            // 两种情况要分开：已经开播过的（会话在 Speaking 相）不能再记一轮，
            // 只能补上这句话然后收尾；还没开播的才走 `turn_ready`。
            let speaking = matches!(with_session(|s| s.phase().as_str()), Some("speaking"));
            if speaking {
                with_session(|s| s.note_reply(format!("（没说出来：{e}）")));
                with_session(|s| s.speaking_done(std::time::Duration::ZERO));
                with_session(|s| s.fail(format!("这一轮没说完: {e}")));
            } else {
                if let Some(Err(e)) = with_session(|s| s.turn_ready(heard, None)) {
                    log::warn!("通话会话记录失败: {e}");
                }
                with_session(|s| s.fail(format!("这一轮没拿到回答: {e}")));
            }
            return;
        }
    };
    println!("🔊 {reply}");
    talk::note_turn_ok();
    let tm = timings::finish("ok");
    host::emit("turn", host::turn_payload_with_timings("idle", turn_no, tm.as_ref()));
    // 全文补进这一轮（进 Speaking 相时还没有它）。
    if let Some(Err(e)) = with_session(|s| s.note_reply(reply.clone())) {
        log::warn!("补记回答失败: {e}");
    }
    {
        log::info!("通话播完，用时 {:.2}s", played.as_secs_f32());
        // ⚠️ 这一轮的总时长要在 `speaking_done` **之前**读：
        // 那个调用会把计时起点清掉，之后读永远是 0（实测踩到，
        // 日志里出现过自相矛盾的「1 轮，本轮 0ms」）。
        let turn_ms = with_session(|s| s.turn_elapsed())
            .flatten()
            .map(|d| d.as_millis())
            .unwrap_or(0);
        // 时长要回填进这一轮：它是「被打断」与「播完」唯一的客观区别
        // （被掐掉的那一轮时长会明显短于音频本身）。
        if let Some(Err(e)) = with_session(|s| s.speaking_done(played)) {
            log::warn!("通话会话收尾失败: {e}");
        }
        // 每轮都写一条 info：主循环不会正常退出，所以没有「退出时汇总」
        // 这个时机。「打断了几次」是 V1 的出口判据之一，只放 debug 会在
        // 默认日志级别下丢掉。
        if let Some(s) = with_session(|s| {
            format!(
                "通话统计：{} 轮，相 {}，语言 {}，本轮 {}ms，打断 {} 次（掐掉播放 {} 次）",
                s.turns().len(),
                s.phase().as_str(),
                s.lang().as_str(),
                turn_ms,
                s.barge_ins(),
                s.interrupted_playbacks()
            )
        }) {
            log::info!("{s}");
        }
    }
}

/// 整段回答被下一句作废时的会话收尾：记下这一轮（没有回答），再开下一轮。
/// 正在录的新一句在按键时 `begin_turn` 撞上 Thinking 被拒了，这里补上。
fn superseded_session_steps(heard: &str) {
    if let Some(Err(e)) = with_session(|s| s.turn_ready(heard, None)) {
        log::warn!("通话会话记录失败: {e}");
    }
    let _ = with_session(|s| s.begin_turn());
}

/// launchd 的 job label，`scripts/bundle.sh` 与 plist 里保持一致。
const LAUNCHD_LABEL: &str = "ai.idoris.agentear";

/// 重启自己。改触发键时用——`CGEventTap` 挂在一个跑 `CFRunLoop` 的线程上，
/// 运行时换不掉。
///
/// 两条路径：**由 launchd 托管时必须走 `kickstart`**，因为自己 fork 一个新
/// 实例再退出会绕开 launchd 的单实例保证，落得两个进程同时抢热键；
/// 从终端裸跑时才 re-exec。
pub fn restart_self() {
    // 重启也是一条退出路径：不收拾的话，重启后的新实例会发现端口被
    // 「上一个自己拉起的边车」占着，而那个进程已经没人管了。
    sidecar::shutdown();
    talk::shutdown_spawned();
    qwen3::stop_server("进程重启");
    download::kill_curls();

    let target = format!("gui/{}/{}", unsafe { libc::getuid() }, LAUNCHD_LABEL);
    let managed = std::process::Command::new("/bin/launchctl")
        .args(["print", &target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if managed {
        log::info!("由 launchd 托管，用 kickstart 重启");
        // kickstart -k 会先杀掉当前实例再拉起，所以这行之后本进程就没了
        if let Err(e) = std::process::Command::new("/bin/launchctl")
            .args(["kickstart", "-k", &target])
            .spawn()
        {
            log::error!("launchctl kickstart 失败: {e}");
        }
        return;
    }

    match std::env::current_exe() {
        Ok(exe) => {
            log::info!("非 launchd 托管，re-exec {}", exe.display());
            match std::process::Command::new(exe).spawn() {
                Ok(_) => std::process::exit(0),
                Err(e) => log::error!("re-exec 失败: {e}"),
            }
        }
        Err(e) => log::error!("拿不到自身路径，无法重启: {e}。请手动重启 AgentEar"),
    }
}

/// `--diagnose` 探测麦克风的超时。正常机器上几十毫秒就返回。
const DIAGNOSE_AUDIO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// 设了就整段跳过麦克风探测（集成测试用：它们不需要音频，也不该被 CoreAudio 拖住）。
const DIAGNOSE_SKIP_AUDIO_ENV: &str = "AGENTEAR_DIAGNOSE_SKIP_AUDIO";

/// [`probe_with_timeout`] 的三种失败，`--diagnose` 要如实分开报（别把 panic 说成「卡住」）。
#[derive(Debug, PartialEq)]
enum ProbeFail {
    /// 线程开起来了，但 `limit` 内没返回
    TimedOut,
    /// 线程开起来了，没发结果就结束了（探测 panic）
    Panicked,
    /// 连线程都没开起来
    SpawnFailed(String),
}

/// 在独立线程里跑 `f`，最多等 `limit`；超时线程留着自生自灭。
fn probe_with_timeout<T: Send + 'static>(
    limit: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ProbeFail> {
    use std::sync::mpsc::RecvTimeoutError;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("diagnose-audio-probe".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| ProbeFail::SpawnFailed(e.to_string()))?;
    match rx.recv_timeout(limit) {
        Ok(v) => Ok(v),
        Err(RecvTimeoutError::Timeout) => Err(ProbeFail::TimedOut),
        Err(RecvTimeoutError::Disconnected) => Err(ProbeFail::Panicked),
    }
}

/// 麦克风探测本体（会被 CoreAudio 卡住，必须经 [`probe_with_timeout`] 调用）。
fn probe_input_device() -> Vec<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    match host.default_input_device() {
        Some(d) => {
            let mut v = vec![format!("  默认: {}", d.name().unwrap_or_else(|_| "?".into()))];
            match d.default_input_config() {
                Ok(c) => v.push(format!(
                    "  配置: {} Hz, {} ch, {:?}",
                    c.sample_rate().0,
                    c.channels(),
                    c.sample_format()
                )),
                Err(e) => v.push(format!("  ❌ 读取配置失败: {e}（麦克风权限？）")),
            }
            v
        }
        None => vec!["  ❌ 找不到输入设备".to_string()],
    }
}

/// 环境自检。「按了没反应」时先跑这个。
fn diagnose(vendor: &std::path::Path, data_root: &std::path::Path) -> Result<()> {
    println!("=== AgentEar 环境自检 ===\n");

    let trusted = hotkey::is_accessibility_trusted();
    println!("辅助功能权限: {}", if trusted { "✅ 已授予" } else { "❌ 未授予" });
    println!(
        "  → 触发键将是: {}",
        if trusted { "右 Command" } else { "Ctrl+Shift+R（降级）" }
    );
    if !trusted {
        println!("  → 想用右 Command：系统设置 → 隐私与安全性 → 辅助功能，勾选本程序后重启");
    }

    println!("\n音频输入设备:");
    // CoreAudio 在麦克风 TCC 待授权 / coreaudiod 无响应时，查设备与配置的调用会
    // 一直不返回（FU-22：sample 抓到卡在 AudioDeviceCreateIOProcID 一带）。
    // 放到独立线程 + 超时：超时就报「无响应」并继续其余自检。
    // **线程会泄漏**：CoreAudio 调用没法取消，卡住的线程一直留到进程退出被带走——
    // `--diagnose` 是一次性命令，打完报告就退出，可以接受。
    if std::env::var_os(DIAGNOSE_SKIP_AUDIO_ENV).is_some() {
        println!("  ⚪ 已跳过（{DIAGNOSE_SKIP_AUDIO_ENV} 已设置，测试/无人值守用）");
    } else {
        match probe_with_timeout(DIAGNOSE_AUDIO_TIMEOUT, probe_input_device) {
            Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
            Err(ProbeFail::TimedOut) => println!(
                "  ❌ 麦克风无响应（{} s 没返回，可能在等待麦克风授权或设备被占用）；继续其余自检",
                DIAGNOSE_AUDIO_TIMEOUT.as_secs()
            ),
            Err(ProbeFail::Panicked) => {
                println!("  ❌ 麦克风探测自己崩了（探测线程 panic，不是卡住）；继续其余自检")
            }
            Err(ProbeFail::SpawnFailed(e)) => {
                println!("  ❌ 没能起麦克风探测线程：{e}；继续其余自检")
            }
        }
    }

    println!("\nASR 依赖（所选引擎：SenseVoice+VAD）:");
    let bin = vendor.join("bin/llama-funasr-sensevoice");
    println!(
        "  {} 二进制: {}",
        if bin.exists() { "✅" } else { "❌" },
        bin.display()
    );
    match builtin_models::resolve(vendor, Some(data_root), &bin) {
        Some((m, v)) => {
            println!("  ✅ 模型对已就绪: {}", m.display());
            println!("     VAD: {}", v.display());
        }
        None => {
            println!("  ⚪ 模型对尚未安装——录音会保存，识别会提示未准备");
            println!(
                "     旧 bundle: {}",
                vendor
                    .join("models")
                    .join(builtin_models::SENSEVOICE.file)
                    .display()
            );
            println!(
                "     新数据目录: {}",
                data_root
                    .join("models")
                    .join(builtin_models::SENSEVOICE.file)
                    .display()
            );
        }
    }

    // Qwen3-ASR 同样是可选项，没装用 ⚪。
    {
        let c = config::get();
        println!(
            "\nQwen3-ASR（可选，设置窗口里按需下载；当前识别引擎：{}）:",
            match c.asr_backend {
                engine::AsrBackend::Builtin => "SenseVoice（随包）".to_string(),
                engine::AsrBackend::SpeechSwift => format!(
                    "{}，{}",
                    c.qwen3_model.label(),
                    if c.qwen3_resident { "常驻" } else { "逐次调用" }
                ),
            }
        );
        let rt = qwen3::runtime_installed();
        println!(
            "  {} speech-swift {} 运行时（上游基线 {}，T3.5.9 方案 B-lite 自编 + 打补丁）: {}",
            if rt { "✅" } else { "⚪" },
            qwen3::SPEECH_VERSION,
            qwen3::UPSTREAM_TAG,
            qwen3::speech_bin().map(|p| p.display().to_string()).unwrap_or_default()
        );
        if rt {
            if let Some(b) = qwen3::speech_bin() {
                if qwen3::has_quarantine(&b) {
                    println!("    ⚠️ 带着 com.apple.quarantine，Gatekeeper 会拦住它——在设置里重新下载一次");
                }
            }
        }
        for m in qwen3::Qwen3Model::ALL {
            println!(
                "  {} {}（{:.0} MB）{}",
                if qwen3::model_installed(m) { "✅" } else { "⚪" },
                m.label(),
                m.total_bytes() as f64 / 1e6,
                if qwen3::model_installed(m) { "" } else { " 未下载" }
            );
        }
    }

    // 泰语是**可选**链路：缺东西不是故障，是「还没装」。
    // 所以这里不用 ❌ 而用 ⚪，免得自检看起来像是坏了。
    println!("\n泰语识别（可选，按需下载）:");
    let wbin = vendor.join("bin/whisper-cli");
    println!(
        "  {} 引擎: {}",
        if wbin.exists() { "✅" } else { "⚪" },
        wbin.display()
    );
    match download::path_of(&download::THAI) {
        Some(m) => {
            // 判据必须是 `is_installed`（清单 + 体积），**不能是 `exists()`**。
            // 用 exists 的话，删掉清单、清单里 sha 对不上、文件被截断
            // 这三种坏情况自检全都报 ✅，而实际一录音就失败——
            // 自检骗人比没有自检更糟。
            // 判据必须是 `is_installed`（记录 + 体积 + 引擎指纹），
            // **不能是 `exists()`**。用 exists 的话，删掉记录、记录对不上、
            // 文件被截断、引擎换了这几种坏情况自检全都报 ✅，
            // 而实际一录音就失败——自检骗人比没有自检更糟。
            let issue = download::install_issue(&download::THAI);
            let size = m.metadata().map(|x| x.len() / 1048576).unwrap_or(0);
            println!(
                "  {} 模型: {} ({} MiB{})",
                if issue.is_none() { "✅" } else { "⚪" },
                m.display(),
                size,
                issue.map(|r| format!("，{r}")).unwrap_or_default()
            );
        }
        None => println!("  ⚪ 模型: 数据目录未初始化"),
    }
    println!("  当前识别语言: {:?}", config::get().asr_lang);

    // 术语纠错也是**可选**链路：没起服务不是故障。
    let cfg = config::get();
    let url = cfg.llm_url.clone().unwrap_or_else(|| correct::DEFAULT_URL.into());
    println!("\n技术术语纠错（可选，需要 LLM 边车）:");
    println!("  开关: {}", if cfg.correct_terms { "✅ 开" } else { "⚪ 关" });
    let reachable = correct::Corrector::new(&url).probe();
    match &reachable {
        Ok(()) => println!("  ✅ 服务: {url}"),
        Err(e) => {
            println!("  ⚪ 服务: {url} —— {e}");
            println!("     启动：scripts/serve-llm.sh（首次需先跑 scripts/setup-llm.sh）");
        }
    }
    if cfg.correct_terms && reachable.is_err() {
        // 这个组合每次录音都会白等一次超时，值得单独喊一嗓子
        println!("  ⚠️ 开关是开的但服务没起——每次录音会多等一次超时后才上屏");
    }

    // 通话（M3）同样是**可选**链路：两个边车都要单独起，没起不是故障。
    // 但**必须在这里能看出来**：通话失败的症状是「按了键只上屏、没有声音」，
    // 而那两个边车跑在别的进程里，光看 AgentEar 自己什么都看不出来
    // （菜单栏那三个坑记的是同一类教训：症状都是「按了没反应」）。
    println!("\n实时通话（可选，需要两个边车）:");
    println!(
        "  模式: {}（talk_mode = {}）",
        match cfg.talk_mode {
            config::TalkMode::InputMethod => "⚪ 输入法（只上屏，不出声）",
            config::TalkMode::Conversation => "✅ 对话（说一句答一句）",
        },
        cfg.talk_mode.as_str()
    );
    let talk_cfg_engines = talk::Engines::from_config(&cfg);
    let llm_url = cfg
        .talk_llm_url
        .clone()
        .unwrap_or_else(|| talk::DEFAULT_LLM_URL.to_string());
    let tts_url = cfg
        .tts_url
        .clone()
        .unwrap_or_else(|| talk::DEFAULT_TTS_URL.to_string());
    println!(
        "  LLM 引擎: {} @ {}",
        talk_cfg_engines.llm.name(),
        if cfg.talk_llm_engine == "mock" {
            "(内置 mock，不连服务)"
        } else {
            &llm_url
        }
    );
    println!(
        "  TTS 引擎: {} @ {}",
        talk_cfg_engines.tts.name(),
        talk_cfg_engines.tts.endpoint().unwrap_or("(内置 say)")
    );
    // ⚠️ 两条「谁没起」要真的**分别**记下来，最后那句警告只在**确实缺东西**时打。
    // 曾经写成无条件打——两个边车都在跑也照样喊「有一个没起」，
    // 而自检骗人比没有自检更糟（这个仓库为这条栽过不止一次）。
    let mut missing: Vec<&str> = Vec::new();
    if cfg.talk_llm_engine != "mock" {
        match talk::probe_health(&llm_url) {
            (talk::EndpointHealth::Up, _) => println!("  ✅ LLM 边车在跑"),
            (talk::EndpointHealth::Down, detail) => {
                println!("  ⚪ LLM 边车: {detail}");
                println!("     启动：scripts/serve-talk-llm.sh（首次需先跑 scripts/setup-talk.sh）");
                missing.push("LLM");
            }
            // 端口被别的程序占着：**不能**只报「没起」——用户照着去起，
            // 边车会撞端口立刻退出（2026-09-26 的真实情形）。
            (talk::EndpointHealth::WrongService, detail) => {
                let relocate = cfg.talk_autostart && !cfg.talk_llm_start_command.is_empty();
                println!(
                    "  {} {}",
                    if relocate { "⚠️" } else { "❌" },
                    talk::describe_port_taken("LLM", &llm_url, &detail, relocate)
                );
                // 守护进程这会儿可能已经换端口拉起来了（运行态记录里有）——
                // 自检是另一个进程，看不到它的内存，只能读那份记录再探一次。
                match talk::relocated_live("LLM", &llm_url) {
                    Some(u) => println!("     ↪ 正在用避让端口：{u}（✅ 在跑）"),
                    None => missing.push("LLM"),
                }
            }
        }
    }
    if cfg.talk_tts_engine != "say" {
        match talk::probe_health(&tts_url) {
            (talk::EndpointHealth::Up, _) => println!("  ✅ TTS 边车在跑"),
            (talk::EndpointHealth::Down, detail) => {
                println!("  ⚪ TTS 边车: {detail}");
                println!("     启动：scripts/serve-tts.sh（首次需先跑 scripts/setup-talk.sh）");
                missing.push("TTS");
            }
            // 端口被别的程序占着：**不能**只报「没起」——用户照着去起，
            // 边车会撞端口立刻退出（2026-09-26 的真实情形）。
            (talk::EndpointHealth::WrongService, detail) => {
                let relocate = cfg.talk_autostart && !cfg.talk_tts_start_command.is_empty();
                println!(
                    "  {} {}",
                    if relocate { "⚠️" } else { "❌" },
                    talk::describe_port_taken("TTS", &tts_url, &detail, relocate)
                );
                // 守护进程这会儿可能已经换端口拉起来了（运行态记录里有）——
                // 自检是另一个进程，看不到它的内存，只能读那份记录再探一次。
                match talk::relocated_live("TTS", &tts_url) {
                    Some(u) => println!("     ↪ 正在用避让端口：{u}（✅ 在跑）"),
                    None => missing.push("TTS"),
                }
            }
        }
    }
    println!("  通话语言: {}", cfg.talk_lang.as_str());
    if cfg.talk_mode == config::TalkMode::Conversation && !missing.is_empty() {
        println!(
            "  ⚠️ 对话模式开着，但 {} 边车不可用——这一轮会只有文字没有声音",
            missing.join(" / ")
        );
    }

    println!("\n数据目录: {}", data_root.display());
    Ok(())
}

/// 日志同时写 stderr 和 `~/.agentear/agentear.log`。
///
/// 从 Finder / `open` 启动 .app 时 stderr 无处可去，只有文件日志能看到
/// 发生了什么——这对一个没有主窗口的菜单栏程序是刚需。
fn init_logging() {
    struct Tee(std::fs::File);
    impl std::io::Write for Tee {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), buf);
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let _ = std::io::Write::flush(&mut std::io::stderr());
            self.0.flush()
        }
    }

    let mut b = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("debug"),
    );
    b.format_timestamp_millis();
    // 声纹推理用的 tract 在 debug 级别每编译一次模型打约 2300 行优化日志，
    // 而本进程默认是 debug：不压住的话每验证一次口令就往 agentear.log 灌两千多行。
    for m in ["tract_core", "tract_hir", "tract_onnx", "tract_linalg", "tract_data", "tract_nnef"] {
        b.filter_module(m, log::LevelFilter::Warn);
    }

    if let Ok(root) = data_root() {
        let _ = std::fs::create_dir_all(&root);
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("agentear.log"))
        {
            b.target(env_logger::Target::Pipe(Box::new(Tee(f))));
        }
    }
    b.init();
}

#[cfg(not(test))]
fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut cb = arboard::Clipboard::new()?;
    cb.set_text(text.to_string())?;
    Ok(())
}

/// 测试不碰真剪贴板：记到内存，供断言「被截下的轮次没进剪贴板」。
#[cfg(test)]
fn copy_to_clipboard(text: &str) -> Result<()> {
    test_seams::CLIPBOARD.with(|c| c.borrow_mut().push(text.to_string()));
    Ok(())
}

/// 取 `--flag` **紧跟着的那个值**，与参数顺序无关。
///
/// ## 为什么不能用 `args[1] == "--xxx"`
///
/// 加 `--asr-backend` 时踩到过：`--asr-backend speech_swift --transcribe x.wav`
/// 会让 `args[1]` 变成 `--asr-backend`，于是 `--transcribe` 分支被整个跳过，
/// **程序静默变成守护进程** —— 用户看到菜单栏帮助而不是转写结果，且没有任何报错。
/// 静默降级比报错难查得多。
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

/// 全局选项（不属于任何子命令，可以出现在任意位置）。
///
/// 集中列出来是为了让 `args_after` 能把它们从子命令的参数里剔掉——
/// 否则 `--asr-backend x --search 关键词` 会把 `--asr-backend x`
/// 一起拼进搜索词。
const GLOBAL_FLAGS_WITH_VALUE: &[&str] = &["--asr-backend", "--lang"];

/// 取子命令 `flag` 之后的参数，**剔除全局选项及其值**。
///
/// ⚠️ 这仍然是个简化的解析器，不是完整的 CLI 解析。
/// 它挡不住「值恰好等于另一个选项名」这类情况（`--classify --search`）。
/// 真正的修法是换 `clap`，那是独立的一次重构（见 `docs/agent/tasks.md` T3.4.5），
/// 不该混在引擎适配层这个改动里。
fn args_after<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    let Some(i) = args.iter().position(|a| a == flag) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut skip_next = false;
    for a in &args[i + 1..] {
        if skip_next {
            skip_next = false;
            continue;
        }
        if GLOBAL_FLAGS_WITH_VALUE.contains(&a.as_str()) {
            skip_next = true;
            continue;
        }
        out.push(a.as_str());
    }
    out
}

/// `AGENTEAR_DATA` 优先。App Sandbox 里没有这个变量时，数据放进该应用的容器，
/// 不写真实的 `~/.agentear`（沙箱会拒绝）。未开沙箱时路径不变。
///
/// ⚠️ 沙箱进程里 `HOME` 本身通常**已经是**容器的 `Data` 目录（未核实，见
/// `docs/app-store.md`）；此时再拼一遍 `Library/Containers/<id>/Data` 会嵌套成
/// 容器套容器。所以 `home` 已经落在容器里就直接用 `home/.agentear`。
pub(crate) fn resolve_data_root(
    override_path: Option<&str>,
    sandbox_id: Option<&str>,
    home: &std::path::Path,
) -> PathBuf {
    if let Some(p) = override_path {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(id) = sandbox_id {
        if !id.is_empty() {
            let container = std::path::Path::new("Library/Containers")
                .join(id)
                .join("Data");
            if home.ends_with(&container) {
                return home.join(".agentear");
            }
            return home.join(container).join(".agentear");
        }
    }
    home.join(".agentear")
}

pub(crate) fn data_root() -> Result<PathBuf> {
    // 显式覆盖不需要 home：取不到 home 时，设了 AGENTEAR_DATA 仍然要能用（#118 评审 N1）。
    let override_path = std::env::var("AGENTEAR_DATA").ok();
    if let Some(p) = override_path.as_deref().filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let home = dirs::home_dir().context("找不到 home 目录")?;
    let sandbox_id = std::env::var("APP_SANDBOX_CONTAINER_ID").ok();
    Ok(resolve_data_root(
        override_path.as_deref(),
        sandbox_id.as_deref(),
        &home,
    ))
}

/// vendor/ 里放 ASR 二进制和模型。
///
/// 查找顺序：环境变量 → .app bundle 内的 Resources → 源码树。
/// 打包后可执行文件在 `AgentEar.app/Contents/MacOS/`，
/// vendor 在 `AgentEar.app/Contents/Resources/vendor`。
/// 只处理文字、不碰音频的子命令，以及 diagnose/模型预下载这类不需要 ASR
/// 已就绪就能跑的子命令：都不该被 ASR 依赖检查挡住。
const TEXT_ONLY_SUBCOMMANDS: &[&str] = &[
    "--match-command",
    "--commands",
    "--run-command",
    "--say",
    "--ask",
    "--briefing-say",
    "--fetch-melo",
    "--translate",
    "--cue",
    "--cue-wav",
    "--timings",
    "--diagnose",
    "--fetch-thai",
    // 声纹子命令本身不转写：enroll/score 只算向量，fetch 只下模型，rule 只改配置。
    // --voiceprint-verify 带 --text 时转写由调用方给、也不需要 ASR（见下方特判）。
    "--voiceprint-enroll",
    "--voiceprint-fetch",
    "--voiceprint-rule",
    "--voiceprint-score",
];

/// 这次运行要不要先做 ASR 依赖检查。守护进程（无子命令）和一切会转写的子命令都要；
/// 只有纯文字的子命令不要。**同时带了会转写的子命令时仍然要**（保守方向）。
fn needs_asr_preflight(args: &[String]) -> bool {
    const NEEDS_AUDIO: &[&str] = &["--transcribe", "--talk-turn", "--add-command-wav", "--asr-bench"];
    // --voiceprint-verify 不带 --text 时要走守护进程同一个 asr.transcribe，算会转写的
    let vp_verify = args.iter().any(|a| a == "--voiceprint-verify");
    let vp_verify_with_text = vp_verify && args.iter().any(|a| a == "--text");
    let text_only = vp_verify_with_text
        || args.iter().any(|a| TEXT_ONLY_SUBCOMMANDS.contains(&a.as_str()));
    let audio =
        args.iter().any(|a| NEEDS_AUDIO.contains(&a.as_str())) || (vp_verify && !vp_verify_with_text);
    !text_only || audio
}

/// `--transcribe ... --lang th|auto` 的显式语言要在 preflight 之前就生效。
///
/// 修复前 preflight 只看 `cfg.asr_lang`（存储配置，默认 Auto）：配置是
/// Auto、显式传了 `--lang th`、又没装 SenseVoice 时，preflight(Auto) 会在
/// 真正解析 `--lang` 之前就因为 Auto 分支要的 SenseVoice 未就绪而报错退出，
/// 泰语本来是独立于 SenseVoice 的，却被 Auto 的检查挡住了。
///
/// **只读不写**：返回值只影响这一次 preflight/transcribe 用哪个语言，
/// 不改 `cfg.asr_lang`，存储配置和菜单里的勾选都不受影响。
/// 只在真有 `--transcribe` 时才看 `--lang`——`--talk-turn` 等子命令的
/// `--lang` 是 `talk::TalkLang`（zh/en/th），语义不同，不归这个函数管，
/// Qwen3 恢复期退回 SenseVoice 的那条逻辑也不经过这里。
fn transcribe_lang(args: &[String], stored: asr::AsrLang) -> Result<asr::AsrLang> {
    if !args.iter().any(|a| a == "--transcribe") {
        return Ok(stored);
    }
    match args.iter().position(|a| a == "--lang") {
        Some(i) => match args.get(i + 1).map(String::as_str) {
            Some("th") | Some("thai") => Ok(asr::AsrLang::Thai),
            Some("auto") => Ok(asr::AsrLang::Auto),
            Some(other) => anyhow::bail!("--lang 只认 th / auto，收到 {other:?}"),
            None => anyhow::bail!("--lang 后面要跟语言（th 或 auto）"),
        },
        None => Ok(stored),
    }
}

/// 跳过 preflight 的 `--diagnose`/`--fetch-thai` 仍参与 Qwen3 恢复判定，
/// 否则下面的退回会把用户的 speech_swift 持久化改成 builtin、丢掉恢复标记。
fn reconciles_asr_backend(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--diagnose" || a == "--fetch-thai")
}

/// 守护进程启动期只放行类型化的「模型对未就绪」；其他 preflight 错误
/// （speech 契约失败、引擎二进制缺失等）必须仍然致命退出。
fn is_model_pair_not_ready(e: &anyhow::Error) -> bool {
    e.downcast_ref::<asr::ModelPairNotReady>().is_some()
}

fn vendor_root() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("AGENTEAR_VENDOR") {
        return Ok(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        // .../Contents/MacOS/AgentEar → .../Contents/Resources/vendor
        if let Some(contents) = exe.parent().and_then(|p| p.parent()) {
            let bundled = contents.join("Resources/vendor");
            if bundled.exists() {
                return Ok(bundled);
            }
        }
    }
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor"))
}

/// 测试用的临时目录。**必须能被并行跑的多个测试同时用。**
///
/// ⚠️ 原来三个模块各自写的是 `{pid}-{SystemTime::now().as_nanos()}`，
/// 看着够唯一，实际会撞：**macOS 上 realtime 时钟的分辨率约 1 µs**，
/// 实测连续两次取到的纳秒值相同的情况占 **91.6%**（20 万次里 18.3 万次）。
/// 测试是并行跑的（默认多线程），两个模块的 `tmpdir()` 落在同一个时钟刻度
/// 就指向**同一个目录**，于是互相覆盖对方写的文件。
///
/// 症状正是 FU-16 里那条查不出身份的 flake：**随机有一条用例失败，
/// 而且每次还不是同一条**。2026-09-14 复现并定位：
/// 连跑 20 次全量 `cargo test` 失败 1 次，失败用例是
/// `deliver::tests::drain_retries_what_the_last_run_left_behind` 与
/// `kb::tests::identity_is_the_full_hash_not_a_prefix`**两个不同模块里的
/// 不同用例**——单个用例自己有 bug 不会长这样，共享的临时目录才会。
///
/// 修法：名字里再加一个**进程内单调递增的计数器**，它不依赖时钟分辨率。
/// 时钟那一项保留，是为了不同进程（并行跑多份 `cargo test`）之间仍然不同。
/// `agentear --match-command <文本> --json` 的输出：一个 `agentear.proposal/1` 对象。
///
/// ⚠️ **这是冻结契约**（ADR-0008 §3；schema 在 `contracts/schema/agentear.proposal.v1.schema.json`）。
/// 抽成函数是为了让测试走**同一条代码路径**校验 schema（`contract_tests`），
/// 不必跑二进制——二进制入口在没有 ASR vendor 的机器（CI）上跑不到这里。
/// **绝不执行**任何东西，只把「命中了什么、要不要确认、对象是谁」结构化交出去。
fn proposal_json(all: &[commands::Command], text: &str, dir: &std::path::Path) -> serde_json::Value {
    let hit = commands::match_text(all, text);
    let opt_in = hit
        .as_ref()
        .and_then(|h| all.iter().find(|c| c.phrase == h.phrase))
        .map(|c| c.confirm)
        .unwrap_or(false);
    let needs_confirm = hit
        .as_ref()
        .map(|h| commands::needs_confirm(&h.action, opt_in))
        .unwrap_or(false);
    serde_json::json!({
        "schema": "agentear.proposal/1",
        "text": text,
        "normalized": commands::normalize(text),
        "matched": hit.as_ref().map(|h| h.phrase.clone()),
        "rest": hit.as_ref().map(|h| h.rest.clone()),
        "action": hit.as_ref().map(|h| &h.action),
        "needs_confirm": needs_confirm,
        // ⚠️ **只有真要确认时才有 prompt**：宿主不该拿到一句
        // 「要执行 style」这种内部动作名去显示（那是写给人看的问句，
        // 不是通用的动作描述）。契约收紧成「有确认才有问句」。
        "prompt": if needs_confirm {
            hit.as_ref().map(|h| commands::confirm_prompt(&h.action, &h.rest, text))
        } else {
            None
        },
        "command_count": all.len(),
        "commands_path": commands::path_in(dir).display().to_string(),
    })
}

#[cfg(test)]
pub mod testutil {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub fn tmpdir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

#[cfg(test)]
mod cli_tests {
    use super::flag_value;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// 钉住那个真踩到的 bug：子命令的识别**不能依赖参数位置**。
    ///
    /// 事故形态：`--asr-backend speech_swift --transcribe x.wav` 里
    /// `args[1]` 是 `--asr-backend`，旧写法 `args[1] == "--transcribe"`
    /// 会跳过整个分支，程序**静默变成守护进程**——没有报错，
    /// 用户只看到菜单栏帮助。
    #[test]
    fn subcommand_is_found_regardless_of_position() {
        let a = args(&["agentear", "--asr-backend", "speech_swift", "--transcribe", "x.wav"]);
        assert_eq!(flag_value(&a, "--transcribe"), Some("x.wav"));
        assert_eq!(flag_value(&a, "--asr-backend"), Some("speech_swift"));

        // 反过来放也要一样
        let b = args(&["agentear", "--transcribe", "x.wav", "--asr-backend", "builtin"]);
        assert_eq!(flag_value(&b, "--transcribe"), Some("x.wav"));
        assert_eq!(flag_value(&b, "--asr-backend"), Some("builtin"));
    }

    /// 取的是「紧跟着的那个值」，不是「出现过就算」——
    /// 否则 `--transcribe th.wav` 里的文件名会被当成语言选择。
    #[test]
    fn takes_the_value_right_after_the_flag() {
        let a = args(&["agentear", "--transcribe", "th.wav", "--lang", "auto"]);
        assert_eq!(flag_value(&a, "--lang"), Some("auto"), "不能被文件名 th.wav 干扰");
    }

    #[test]
    fn missing_value_is_none_not_panic() {
        let a = args(&["agentear", "--transcribe"]);
        assert_eq!(flag_value(&a, "--transcribe"), None);
        assert_eq!(flag_value(&a, "--nonexistent"), None);
    }
}

/// `agentear.proposal/1` 的实现与 `contracts/schema` 不许漂移。
///
/// 走的是 `--match-command --json` **同一个函数**（`proposal_json`），
/// 覆盖四种形态：没命中、本机内置动作、mailto（要确认）、http_post（要确认）。
#[cfg(test)]
mod contract_tests {
    use super::*;

    const BASE: &str = "https://github.com/iDoris-ai/AgentEar/contracts/schema/";

    fn validator() -> (boon::Schemas, boon::SchemaIndex) {
        let mut schemas = boon::Schemas::new();
        let mut c = boon::Compiler::new();
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../contracts/schema/agentear.proposal.v1.schema.json"
        ))
        .unwrap();
        let url = format!("{BASE}agentear.proposal.v1.schema.json");
        c.add_resource(&url, v).unwrap();
        let idx = c.compile(&url, &mut schemas).unwrap();
        (schemas, idx)
    }

    #[test]
    fn real_proposals_match_the_frozen_schema() {
        let (schemas, idx) = validator();
        let mut all = commands::default_commands();
        all.push(commands::Command {
            phrase: "记到notion".into(),
            action: commands::Action::HttpPost {
                url: "https://example.com/hook".into(),
                body: r#"{"text":"{rest}"}"#.into(),
            },
            ..all[0].clone()
        });
        // check_scheme 先 trim、不分大小写——schema 必须跟它一样宽，否则用户这么写的指令
        // 会产出一个「实现认为合法、契约认为非法」的 proposal（自审时抓到的漂移）。
        all.push(commands::Command {
            phrase: "打开大写".into(),
            action: commands::Action::OpenUrl { url: " HTTPS://Example.com/?q={rest}".into() },
            ..all[0].clone()
        });
        let dir = std::path::Path::new("/tmp/agentear-contract-test");
        let cases = [
            ("今天天气怎么样", None, false),
            ("说粤语", Some("builtin"), false),
            ("发邮件给 a@b.com 讨论 AEC", Some("open_url"), true),
            ("记到notion 明天要测 AEC", Some("http_post"), true),
            ("搜索 Talk.rs", Some("open_url"), false),
            ("翻译成英文：你好", Some("builtin"), false),
            ("关闭翻译", Some("builtin"), false),
            ("打开大写 rust", Some("open_url"), false),
        ];
        for (text, kind, confirm) in cases {
            let v = proposal_json(&all, text, dir);
            if let Err(e) = schemas.validate(&v, idx) {
                panic!("「{text}」的真实输出不符合 schema：{e:#}\n{v:#}");
            }
            // 防止「schema 放得太宽所以什么都过」：逐条核对确实走到了预期分支。
            assert_eq!(v["action"]["type"].as_str(), kind, "「{text}」命中分支不对：{v:#}");
            assert_eq!(v["needs_confirm"], confirm, "「{text}」needs_confirm 不对：{v:#}");
        }
    }
}

/// 守护进程里「附着到宿主」那几处接线（指令轮次、确认答复、路径去用户名）。
/// 默认配置是输入法模式：确认问句不会念出来，测试不出声；不起守护进程。
#[cfg(test)]
mod host_wiring_tests {
    use super::*;
    use std::sync::Arc;

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn setup() -> (std::sync::MutexGuard<'static, ()>, store::Store, config::Config) {
        let g = host::test_guard();
        let dir = testutil::tmpdir("agentear-host-wiring");
        let store = store::Store::open(&dir).unwrap();
        drop_pending("测试开始");
        (g, store, config::Config::default())
    }

    fn events_of(fake: &host::FakeHost, ty: &str) -> Vec<serde_json::Value> {
        assert!(host::flush(Duration::from_secs(2)));
        fake.events_of(ty)
    }

    /// 指向没人监听的端口：翻译请求必然失败，走「退回原文」那条真路径（不依赖任何边车）。
    fn dead_llm_cfg() -> config::Config {
        let mut cfg = config::Config::default();
        cfg.talk_llm_url = Some("http://127.0.0.1:9".into());
        cfg
    }

    /// 假的 OpenAI 兼容端点：每个请求都回同一段 `content`，记下请求数与最后一个请求体。
    /// 让测试能走**成功路径**（上屏的是译文、写了译文文件），也能证明某条 guard
    /// 「没有发请求」（请求数 = 0）。
    struct FakeLlm {
        url: String,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        last_body: Arc<std::sync::Mutex<String>>,
    }

    impl FakeLlm {
        fn start(content: &'static str) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let last_body = Arc::new(std::sync::Mutex::new(String::new()));
            let (h, lb) = (hits.clone(), last_body.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut st) = stream else { continue };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let body = loop {
                        let n = st.read(&mut chunk).unwrap_or(0);
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(i) = text.find("\r\n\r\n") {
                            let len = text[..i]
                                .lines()
                                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                                .unwrap_or(0);
                            if buf.len() >= i + 4 + len || n == 0 {
                                break text[i + 4..].to_string();
                            }
                        } else if n == 0 {
                            break String::new();
                        }
                    };
                    h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    *lb.lock().unwrap() = body;
                    let out = serde_json::json!({"choices":[{"finish_reason":"stop","message":{"content":content}}]}).to_string();
                    let _ = write!(
                        st,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        out.len(),
                        out
                    );
                }
            });
            Self { url, hits, last_body }
        }
        fn hits(&self) -> usize {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn cfg(&self) -> config::Config {
            let mut cfg = config::Config::default();
            cfg.talk_llm_url = Some(self.url.clone());
            cfg
        }
        /// 最后一次请求里 user 消息的内容。
        fn last_user(&self) -> String {
            let v: serde_json::Value = serde_json::from_str(&self.last_body.lock().unwrap()).unwrap();
            v["messages"][1]["content"].as_str().unwrap().to_string()
        }
    }

    fn translation_file(store: &store::Store, lang: &str) -> Option<String> {
        std::fs::read_to_string(store.root().join(format!("derived/translations/{HASH}.{lang}.txt"))).ok()
    }

    #[test]
    fn deliver_text_is_the_original_by_default_and_never_calls_the_llm() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Hello");
        let d = deliver_text(&store, &llm.cfg(), HASH, "你好世界");
        assert_eq!(d.text, "你好世界");
        assert!(!d.consumed_by_translate_command);
        assert_eq!(llm.hits(), 0, "默认 off：不发请求");
        assert!(translation_file(&store, "en").is_none());
    }

    #[test]
    fn deliver_text_success_delivers_the_translation_and_records_it() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Hello world");
        let mut cfg = llm.cfg();
        cfg.input_translate = config::InputTranslate::En;
        let d = deliver_text(&store, &cfg, HASH, "你好世界");
        assert_eq!(d.text, "Hello world", "上屏的是译文");
        assert!(!d.consumed_by_translate_command);
        assert_eq!(llm.hits(), 1);
        assert_eq!(llm.last_user(), "你好世界", "送去翻译的是原文");
        assert_eq!(translation_file(&store, "en").as_deref(), Some("Hello world"), "译文落盘了");
        assert!(!store.root().join(format!("derived/transcripts/{HASH}.txt")).exists(), "不动转写文件");
    }

    #[test]
    fn deliver_text_sanitizes_a_multiline_translation() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("line1\nrm -rf /\r\x1b[0m end");
        let mut cfg = llm.cfg();
        cfg.input_translate = config::InputTranslate::En;
        let d = deliver_text(&store, &cfg, HASH, "你好");
        assert_eq!(d.text, "line1 rm -rf / [0m end");
        assert!(!d.text.chars().any(|c| c.is_control()), "{:?}", d.text);
        assert_eq!(translation_file(&store, "en").as_deref(), Some("line1 rm -rf / [0m end"));
    }

    #[test]
    fn deliver_text_failed_translation_falls_back_to_the_original() {
        let (_g, store, _) = setup();
        let mut cfg = dead_llm_cfg();
        cfg.input_translate = config::InputTranslate::En;
        let d = deliver_text(&store, &cfg, HASH, "你好世界");
        assert_eq!(d.text, "你好世界", "边车不通：原文照常上屏");
        assert!(!d.consumed_by_translate_command);
        assert!(translation_file(&store, "en").is_none(), "没译成就不写译文文件");
    }

    #[test]
    fn deliver_text_conversation_mode_never_translates_even_when_it_could() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Hello world"); // 能成功翻译的配置：guard 才有意义
        let mut cfg = llm.cfg();
        cfg.input_translate = config::InputTranslate::En;
        cfg.talk_mode = config::TalkMode::Conversation;
        let d = deliver_text(&store, &cfg, HASH, "你好世界");
        assert_eq!(d.text, "你好世界");
        assert_eq!(llm.hits(), 0, "对话模式不发翻译请求");
        assert!(translation_file(&store, "en").is_none());
    }

    #[test]
    fn one_shot_translates_only_the_slot_and_is_consumed() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Review the Rust code today");
        let cfg = llm.cfg(); // 一次性不要求 input_translate 开着
        let d = deliver_text(&store, &cfg, HASH, "翻译成英文：今天 review Rust 代码");
        assert_eq!(d.text, "Review the Rust code today");
        assert!(d.consumed_by_translate_command);
        assert_eq!(llm.last_user(), "今天 review Rust 代码", "只送槽位，不送指令短语");
        assert_eq!(translation_file(&store, "en").as_deref(), Some("Review the Rust code today"));
        // 失败 → 槽位原文
        let d = deliver_text(&store, &dead_llm_cfg(), HASH, "翻译成英文：今天 review Rust 代码");
        assert_eq!(d.text, "今天 review Rust 代码");
        assert!(d.consumed_by_translate_command);
        // 指令表关了就当普通话（整句原文）
        let mut off = llm.cfg();
        off.commands_enabled = false;
        let n = llm.hits();
        let d = deliver_text(&store, &off, HASH, "翻译成英文：你好");
        assert_eq!(d.text, "翻译成英文：你好");
        assert!(!d.consumed_by_translate_command);
        assert_eq!(llm.hits(), n);
    }

    #[test]
    fn switch_commands_are_not_translated_even_when_translation_is_on() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Turn off translation");
        let mut cfg = llm.cfg();
        cfg.input_translate = config::InputTranslate::En;
        for said in ["关闭翻译", "翻译成英文", "翻译成中文", "开启翻译"] {
            let d = deliver_text(&store, &cfg, HASH, said);
            assert_eq!(d.text, said, "「{said}」不送 LLM、不上屏译文");
            assert!(!d.consumed_by_translate_command, "{said}：开关交给指令轮次执行");
        }
        assert_eq!(llm.hits(), 0, "开关类指令句不发请求");
        // 对照：同一配置下普通句子照常翻译（证明上面不是因为翻译整体失效）
        assert_eq!(deliver_text(&store, &cfg, HASH, "你好世界").text, "Turn off translation");
        assert_eq!(llm.hits(), 1);
    }

    #[test]
    fn one_shot_while_a_confirmation_is_pending_translates_once_and_drops_the_pending() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Hello");
        let cfg = llm.cfg();
        let _ = run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(has_pending());
        let d = deliver_text(&store, &cfg, HASH, "翻译成英文：你好");
        assert!(d.consumed_by_translate_command, "「别的话」= 新指令，在这里一次处理完");
        assert_eq!(d.text, "Hello");
        assert!(!has_pending(), "待确认被作废，指令轮次不会再执行一遍");
        assert_eq!(llm.hits(), 1, "只翻译一次（L2）");
    }

    #[test]
    fn a_confirmation_reply_is_left_to_the_command_turn() {
        let (_g, store, _) = setup();
        let llm = FakeLlm::start("Hello");
        let mut cfg = llm.cfg();
        cfg.input_translate = config::InputTranslate::En;
        let _ = run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(has_pending());
        // 「确认」是答复：不翻译（否则会把「确认」译成 Confirm 再上屏）
        let d = deliver_text(&store, &cfg, HASH, "确认");
        assert!(!d.consumed_by_translate_command);
        assert!(has_pending(), "deliver_text 不动待确认");
        drop_pending("测试结束");
    }

    #[test]
    fn attached_outbound_command_is_proposed_not_run_or_stashed() {
        let (_g, store, cfg) = setup();
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        let turn = run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(matches!(turn, CommandTurn::Asked));
        assert!(!has_pending(), "附着时不许走本地待确认（确认归宿主）");
        assert!(host::has_awaiting());
        let props = events_of(&fake, "proposal");
        assert_eq!(props.len(), 1);
        let p = &props[0]["payload"];
        assert_eq!(p["matched"], "发邮件给");
        assert_eq!(p["needs_confirm"], true);
        assert!(!p["commands_path"].as_str().unwrap().contains('/'), "临时目录不在家目录下：只给文件名");

        // 用户说「确认」→ confirm_reply 指向同一条 proposal，本地仍不执行
        let turn = run_command_turn(&store, &cfg, "确认", HASH);
        assert!(matches!(turn, CommandTurn::Handled));
        let replies = events_of(&fake, "confirm_reply");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["payload"]["reply"], "confirm");
        assert_eq!(replies[0]["payload"]["proposal_event_id"], props[0]["event_id"]);
        assert!(!host::has_awaiting());
        assert!(!has_pending());
        host::detach(&cfg);
    }

    #[test]
    fn attached_other_words_reject_and_fall_through() {
        let (_g, store, cfg) = setup();
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        let turn = run_command_turn(&store, &cfg, "今天天气怎么样", HASH);
        assert!(matches!(turn, CommandTurn::NotMine), "别的话：作废待确认，照常当新一轮");
        let replies = events_of(&fake, "confirm_reply");
        assert_eq!(replies[0]["payload"]["reply"], "reject");
        assert_eq!(replies[0]["payload"]["text"], "今天天气怎么样");
        // 否定
        run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(matches!(run_command_turn(&store, &cfg, "不要发", HASH), CommandTurn::Handled));
        assert_eq!(events_of(&fake, "confirm_reply")[1]["payload"]["reply"], "reject");
        host::detach(&cfg);
    }

    #[test]
    fn attached_keypress_confirms_the_awaiting_proposal() {
        let (_g, store, cfg) = setup();
        assert!(!attached_keypress_confirm(), "独立模式：短按不归宿主");
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        assert!(!attached_keypress_confirm(), "没有待确认时不消费短按");
        run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(attached_keypress_confirm());
        let r = &events_of(&fake, "confirm_reply")[0]["payload"];
        assert_eq!(r["reply"], "confirm");
        assert!(r.get("text").is_none(), "按键确认没有原话");
        assert!(!attached_keypress_confirm(), "只确认一次");
        // 连接已经掉了、还没走 detach：短按**不能**被当成宿主确认悄悄吞掉
        // （宿主收不到，用户以为确认了）。交回本地路径处理。
        run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        fake.set_attached(false);
        assert!(!attached_keypress_confirm(), "连接断了：不消费这次短按");
        host::detach(&cfg);
    }

    // ---------------------------------------------- 声纹口令门的守护进程接线（#164 评审 B1–B3）
    //
    // 走 `finish_recorded`——守护进程松键之后的同一条路径（只把麦克风换成写好的录音段、
    // ASR 换成定死的转写、声纹验证换成假验证器）。执行与否用计数监听判（http_post 真连过来才算）。

    /// 定死转写的 ASR；`hook` 在转写时跑一次，模拟「转写期间」发生的事（待确认过期、用户点菜单…）。
    struct FixedAsr {
        text: &'static str,
        hook: Box<dyn Fn() + Send + Sync>,
    }

    impl engine::AsrEngine for FixedAsr {
        fn name(&self) -> &'static str {
            "fixed"
        }
        fn supports(&self, _: asr::AsrLang) -> bool {
            true
        }
        fn preflight(&self, _: asr::AsrLang) -> Result<()> {
            Ok(())
        }
        fn transcribe(&self, _: &std::path::Path, _: asr::AsrLang) -> Result<asr::Transcript> {
            (self.hook)();
            Ok(asr::Transcript { text: self.text.to_string(), lang: Some("zh".into()) })
        }
    }

    fn asr_says(text: &'static str) -> FixedAsr {
        FixedAsr { text, hook: Box::new(|| {}) }
    }

    /// 测试改的是全局配置（`finish` 现读）：结束时原样放回。
    struct CfgRestore(config::Config);
    impl Drop for CfgRestore {
        fn drop(&mut self) {
            let old = self.0.clone();
            config::update(|c| *c = old);
            test_seams::reset();
        }
    }

    /// 改全局配置，并**钉死输入法模式**：对话模式下普通轮次会起回答线程、念确认问句，
    /// 边车不在时还会走 `say` 提示——测试绝不能出声（2026-12-16 变异测试在 jason 机器上真念过）。
    fn with_cfg(f: impl FnOnce(&mut config::Config)) -> CfgRestore {
        let old = config::get();
        config::update(|c| {
            f(c);
            c.talk_mode = config::TalkMode::InputMethod;
        });
        test_seams::reset();
        CfgRestore(old)
    }

    /// 走一轮：`secs` 秒录音（< 0.3 = 短按），快照在「松键」时取。
    fn vp_turn(store: &store::Store, secs: f32, asr: &FixedAsr) -> State {
        assert_eq!(config::get().talk_mode, config::TalkMode::InputMethod, "测试不许进对话模式（会出声）");
        let gate = gate_snapshot();
        let mut session = store.begin().unwrap();
        let n = (secs * 16_000.0) as usize;
        let pcm: Vec<i16> = (0..n).map(|i| ((i as f32 * 0.05).sin() * 3000.0) as i16).collect();
        session.write(&pcm).unwrap();
        finish_recorded(session, Instant::now(), asr::AsrLang::Auto, Instant::now(), gate, store, asr, None)
            .unwrap()
    }

    fn passed() -> voiceprint::verify::Outcome {
        voiceprint::verify::Outcome::Passed { score: 0.9 }
    }

    fn failed() -> voiceprint::verify::Outcome {
        voiceprint::verify::Outcome::RuleFailed { score: 0.9, why: "测试".into() }
    }

    /// 假验证器 + 调用计数。
    fn fake_verifier(
        mut outcome: impl FnMut() -> voiceprint::verify::Outcome + 'static,
    ) -> std::rc::Rc<std::cell::Cell<usize>> {
        let n = std::rc::Rc::new(std::cell::Cell::new(0));
        let n2 = n.clone();
        test_seams::set_verify(move |_| {
            n2.set(n2.get() + 1);
            outcome()
        });
        n
    }

    fn hits_after_settle(hits: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
        std::thread::sleep(Duration::from_millis(300));
        hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 被截下的一轮：没进剪贴板、没写转写、没写 routes。
    fn assert_swallowed(store: &store::Store) {
        assert!(test_seams::clipboard().is_empty(), "被截下的轮次不许进剪贴板");
        for d in ["derived/transcripts", "routes"] {
            let files: Vec<_> = std::fs::read_dir(store.root().join(d))
                .map(|it| it.flatten().filter(|e| e.path().is_file()).collect())
                .unwrap_or_default();
            assert!(files.is_empty(), "被截下的轮次不许落库：{d} 里有 {files:?}");
        }
    }

    /// 在本地槽里放一条待确认（不经 run_command_turn，附着时也能放）。
    fn stash_local(store: &store::Store, cfg: &config::Config, text: &str) {
        let all = commands::load(store.root()).unwrap();
        let hit = commands::match_text(&all, text).unwrap();
        stash_pending(hit, HASH, text, cfg);
    }

    /// B1：独立模式留下的本地待确认 → 附着 Agent24 → 口令确认开着时短按：**不执行**。
    /// 附着本身就作废本地槽；就算本地槽里还有（直接塞一条），短按也被口令门拦下。
    #[test]
    fn vp_short_press_after_attach_never_runs_a_local_pending() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));

        assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
        assert!(has_pending());
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        assert!(!has_pending(), "附着时本地待确认作废（确认归宿主）");
        assert!(matches!(vp_turn(&store, 0.1, &asr_says("")), State::Idle));
        assert_eq!(hits_after_settle(&hits), 0);

        // 本地槽里仍有一条（附着期间不该有，但别靠这一道）：短按照样拦下
        stash_local(&store, &cfg, "记到钩子 买牛奶");
        // 问句之后那句「请说口令确认」（自动开麦提示）清掉，下面只看短按这一下的提示
        test_seams::NOTICES.with(|n| n.borrow_mut().clear());
        assert!(matches!(vp_turn(&store, 0.1, &asr_says("")), State::Idle));
        assert_eq!(hits_after_settle(&hits), 0, "口令确认开着：短按不许执行本地待确认");
        assert!(has_pending(), "被拦下的短按不动待确认");
        assert!(test_seams::notices().iter().any(|n| n == "请说口令确认"));
        assert!(events_of(&fake, "confirm_reply").is_empty());
        drop_pending("测试结束");
        host::detach(&cfg);
    }

    /// B3：有待确认时，口令不通过 → 不执行、不发 confirm_reply；通过 → 恰好执行一次。
    /// 本地（独立模式）与宿主（附着）两边都验。
    #[test]
    fn vp_gate_failed_passphrase_runs_nothing_passing_runs_exactly_once() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));

        // —— 本地 ——
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let ok = std::rc::Rc::new(std::cell::Cell::new(false));
        let ok2 = ok.clone();
        let calls = fake_verifier(move || if ok2.get() { passed() } else { failed() });
        vp_turn(&store, 1.0, &asr_says("木头桌子27"));
        assert_eq!(calls.get(), 1, "这一轮走了口令验证");
        assert_eq!(hits_after_settle(&hits), 0, "口令不通过：不执行");
        assert!(has_pending(), "不通过：待确认保留，过期前还能再试");
        assert!(test_seams::notices().iter().any(|n| n == "口令不符合规则"));
        assert_swallowed(&store);
        ok.set(true);
        vp_turn(&store, 1.0, &asr_says("木头桌子28"));
        assert_eq!(hits_after_settle(&hits), 1, "口令通过：恰好执行一次");
        assert!(!has_pending());
        assert_swallowed(&store);

        // —— 宿主 ——
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        assert!(host::has_awaiting());
        ok.set(false);
        vp_turn(&store, 1.0, &asr_says("木头桌子29"));
        assert!(events_of(&fake, "confirm_reply").is_empty(), "不通过：不发 confirm_reply");
        assert!(host::has_awaiting());
        ok.set(true);
        vp_turn(&store, 1.0, &asr_says("木头桌子30"));
        let replies = events_of(&fake, "confirm_reply");
        assert_eq!(replies.len(), 1, "通过：恰好一条 confirm_reply");
        assert_eq!(replies[0]["payload"]["reply"], "confirm");
        assert!(replies[0]["payload"].get("text").is_none(), "口令原文不转发给宿主");
        assert!(events_of(&fake, "transcript").is_empty(), "口令不作为转写发给宿主");
        assert_eq!(hits_after_settle(&hits), 1, "附着时本地零执行");
        assert_eq!(calls.get(), 4);
        assert_swallowed(&store);
        host::detach(&cfg);
    }

    /// B3：口令确认开着、有待确认时说「确认」——当口令验（判不过），**不执行**、不上屏。
    #[test]
    fn vp_spoken_confirm_does_not_execute_when_passphrase_is_required() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let calls = fake_verifier(failed);
        vp_turn(&store, 1.0, &asr_says("确认"));
        assert_eq!(calls.get(), 1, "「确认」被当口令送去验证");
        assert_eq!(hits_after_settle(&hits), 0, "说「确认」不能代替口令");
        assert!(has_pending());
        assert_swallowed(&store);
        drop_pending("测试结束");
    }

    /// B2.1：松键时有待确认，转写期间过期——这一轮**照样截下**：不上屏、不进剪贴板、不落库，
    /// 也不再验证（不执行任何东西）。
    #[test]
    fn vp_turn_is_swallowed_even_if_pending_expires_during_asr() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let calls = fake_verifier(passed);
        let asr = FixedAsr {
            text: "木头桌子27",
            hook: Box::new(|| {
                let mut slot = PENDING_CONFIRM.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(p) = slot.as_mut() {
                    p.deadline = Instant::now() - Duration::from_secs(1);
                }
            }),
        };
        vp_turn(&store, 1.0, &asr);
        assert_swallowed(&store);
        assert_eq!(calls.get(), 0, "过期了就不验证（不白占防重放表）");
        assert_eq!(hits_after_settle(&hits), 0);
        assert!(test_seams::notices().iter().any(|n| n.contains("过期")));
        drop_pending("测试结束");
    }

    /// B2.2：被截下的轮次不做术语纠错（口令原文不送纠错边车，也就不会进那行纠错日志），
    /// 验证判的是 ASR 原文。对照：没有待确认的普通一轮照常走到纠错。
    #[test]
    fn vp_intercepted_turn_skips_term_correction() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| {
            c.voiceprint_confirm = true;
            c.correct_terms = true;
            // 指向没人监听的端口：对照组那一轮的纠错 / 标签都快速失败、退回原文
            c.llm_url = Some("http://127.0.0.1:9".into());
        });
        let (url, _hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let seen2 = seen.clone();
        test_seams::set_verify(move |t| {
            *seen2.borrow_mut() = t.to_string();
            failed()
        });
        vp_turn(&store, 1.0, &asr_says("木头桌子27"));
        assert_eq!(test_seams::corrections(), 0, "被截下的轮次不走术语纠错");
        assert_eq!(*seen.borrow(), "木头桌子27", "验证判的是 ASR 原文");
        assert_swallowed(&store);
        drop_pending("测试结束");

        // 对照：没有待确认 → 这一轮照常上屏，也走到了纠错（证明上面的 0 不是因为纠错根本没开）
        vp_turn(&store, 1.0, &asr_says("普通的一句话"));
        assert_eq!(test_seams::corrections(), 1, "普通轮次照常纠错");
        assert_eq!(test_seams::clipboard(), ["普通的一句话"]);
    }

    /// B1 反向：给宿主 proposal 说的口令，验证期间连接断了、本地又冒出一条待确认——
    /// 口令**不许**拿去确认本地那条。
    #[test]
    fn vp_passphrase_for_a_host_proposal_never_confirms_a_local_action() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        assert!(host::has_awaiting());
        let store_root = store.root().to_path_buf();
        let cfg2 = cfg.clone();
        test_seams::set_verify(move |_| {
            // 验证期间：连接断了（回独立模式），本地冒出一条新鲜的待确认
            host::detach(&cfg2);
            let s = store::Store::open(&store_root).unwrap();
            stash_local(&s, &cfg2, "记到钩子 另一件事");
            passed()
        });
        vp_turn(&store, 1.0, &asr_says("木头桌子27"));
        assert_eq!(hits_after_settle(&hits), 0, "宿主那条的口令不许确认本地动作");
        assert!(has_pending(), "本地那条原样留着");
        drop_pending("测试结束");
    }

    /// N4 + 评审变异 3：验证一次收尾只清自己那一代的 VerifyOnce，验证期间新点的录入留着；
    /// 松键之后才点的录入不会把这一轮收成样本 1。
    #[test]
    fn vp_intent_generations_are_respected_by_the_daemon_path() {
        let (_g, store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        voiceprint::session::start_verify_once();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let c2 = calls.clone();
        test_seams::set_verify(move |_| {
            c2.set(c2.get() + 1);
            voiceprint::session::start_enroll(); // 验证期间用户点了「录入声纹」
            passed()
        });
        vp_turn(&store, 1.0, &asr_says("木头桌子27"));
        assert_eq!(calls.get(), 1);
        assert_swallowed(&store);
        let (kind, gen) = voiceprint::session::current();
        assert_eq!(kind, voiceprint::session::IntentKind::Enroll, "验证一次收尾不许清掉新录入");
        voiceprint::session::clear_intent();

        // 松键时没有意图，转写期间才点「录入声纹」：这一轮照常上屏，不收成样本
        let asr = FixedAsr { text: "普通的一句话", hook: Box::new(|| { voiceprint::session::start_enroll(); }) };
        vp_turn(&store, 1.0, &asr);
        assert_eq!(test_seams::clipboard(), ["普通的一句话"], "松键时没有意图：照常上屏");
        let (kind, gen2) = voiceprint::session::current();
        assert_eq!(kind, voiceprint::session::IntentKind::Enroll);
        assert_ne!(gen, gen2);
        assert_eq!(voiceprint::session::push_sample(gen2, vec![0.0; 16000]), Some(1), "新录入从零开始");
        voiceprint::session::clear_intent();
    }

    /// N1 + grok 复核：口令确认开着（现读配置）时，文字「确认」不执行——
    /// 命令行 `--run-command … --reply 确认` 与守护进程走的都是 `run_command_turn` 这一处。
    /// 独立模式：待确认留着；附着：proposal 不取走、不发 confirm_reply。开关关着照旧执行。
    #[test]
    fn text_confirm_is_refused_while_passphrase_is_required() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        // cfg（调用方手里的旧快照）里开关是关的；全局配置此刻是开的——以现读为准
        let c = with_cfg(|c| c.voiceprint_confirm = true);
        assert!(!cfg.voiceprint_confirm);
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        // 问句之后的「请说口令确认」（自动开麦提示）清掉，下面只看文字确认被拒的那句
        test_seams::NOTICES.with(|n| n.borrow_mut().clear());
        assert!(matches!(run_command_turn(&store, &cfg, "确认", HASH), CommandTurn::Handled));
        assert_eq!(hits_after_settle(&hits), 0, "口令确认开着：文字确认不执行");
        assert!(has_pending(), "待确认留着，等口令");
        assert!(test_seams::notices().iter().any(|n| n == "请说口令确认"));

        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        assert!(matches!(run_command_turn(&store, &cfg, "确认", HASH), CommandTurn::Handled));
        assert!(events_of(&fake, "confirm_reply").is_empty(), "附着：不发 confirm");
        assert!(host::has_awaiting(), "proposal 留着");
        host::detach(&cfg);

        drop(c); // 开关关回去：老路照旧
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        run_command_turn(&store, &cfg, "确认", HASH);
        assert_eq!(hits_after_settle(&hits), 1, "开关关着：说确认照旧执行");
    }

    /// grok 复核：松键之后才打开口令确认，短按也不能确认（现读开关）。
    #[test]
    fn short_press_rechecks_the_switch_at_execution_time() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let gate = gate_snapshot(); // 松键时开关还关着
        assert!(!gate.confirm_on);
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let mut session = store.begin().unwrap();
        session.write(&[0i16; 1600]).unwrap();
        finish_recorded(session, Instant::now(), asr::AsrLang::Auto, Instant::now(), gate, &store, &asr_says(""), None)
            .unwrap();
        assert_eq!(hits_after_settle(&hits), 0);
        assert!(has_pending());
        drop_pending("测试结束");
    }

    /// grok 复核 High：按下录音键时有待确认，**录音中**过期 / 附着 Agent24 把本地待确认作废了——
    /// 松键时那张快照里已经没有待确认，靠与按下时那张取并集，这一轮照样截下：
    /// 不上屏、不进剪贴板、不落库、不发宿主，也不执行。
    #[test]
    fn vp_turn_is_swallowed_when_pending_vanishes_while_recording() {
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        let calls = fake_verifier(passed);
        let turn = |gate| {
            let mut session = store.begin().unwrap();
            session.write(&vec![100i16; 16_000]).unwrap();
            finish_recorded(session, Instant::now(), asr::AsrLang::Auto, Instant::now(), gate, &store, &asr_says("木头桌子27"), None)
                .unwrap();
        };

        // ① 录音中过期
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let press = gate_snapshot();
        PENDING_CONFIRM.lock().unwrap().as_mut().unwrap().deadline = Instant::now() - Duration::from_secs(1);
        let gate = release_gate(press);
        assert!(!gate_snapshot().any_pending(), "松键时已经没有待确认");
        turn(gate);
        assert_swallowed(&store);

        // ② 录音中附着 Agent24（附着作废本地待确认）
        drop_pending("下一段");
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let press = gate_snapshot();
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        assert!(!has_pending());
        turn(release_gate(press));
        assert_swallowed(&store);
        assert!(events_of(&fake, "transcript").is_empty(), "口令不发宿主");
        assert!(events_of(&fake, "confirm_reply").is_empty());
        host::detach(&cfg);

        assert_eq!(calls.get(), 0, "待确认已经不在：不验证");
        assert_eq!(hits_after_settle(&hits), 0);
    }

    /// grok 复核：第三段录完、算向量期间点了「删除声纹」——这次录入作废，不把档案写回去。
    #[test]
    fn deleting_the_voiceprint_mid_enroll_is_not_undone_by_the_save() {
        struct DeleteWhileEmbedding(std::path::PathBuf);
        impl voiceprint::verify::VoiceScorer for DeleteWhileEmbedding {
            fn embed(&self, _: &[f32]) -> Result<Vec<f32>> {
                // 菜单「删除声纹」走的同一个入口
                voiceprint::session::cancel_and(|| voiceprint::profile::delete(&self.0).unwrap());
                Ok(vec![1.0; voiceprint::embed::EMBED_DIM])
            }
        }
        struct Plain;
        impl voiceprint::verify::VoiceScorer for Plain {
            fn embed(&self, _: &[f32]) -> Result<Vec<f32>> {
                Ok(vec![1.0; voiceprint::embed::EMBED_DIM])
            }
        }
        let _s = voiceprint::session::test_guard();
        test_seams::reset();
        let root = testutil::tmpdir("agentear-vp-enroll");
        let cfg = config::Config::default();
        let samples = vec![vec![0.0f32; 16_000]; voiceprint::profile::MIN_SAMPLES];
        let path = voiceprint::profile::path_of(&root);

        voiceprint::session::start_enroll();
        let (_, gen) = voiceprint::session::current();
        let _ = voiceprint::session::take_collected(gen);
        finalize_enroll(&cfg, &root, &Plain, gen, &samples);
        assert!(path.exists(), "对照：没删除时照常落盘");

        voiceprint::session::start_enroll();
        let (_, gen) = voiceprint::session::current();
        let _ = voiceprint::session::take_collected(gen);
        finalize_enroll(&cfg, &root, &DeleteWhileEmbedding(root.clone()), gen, &samples);
        assert!(!path.exists(), "删除之后不许被这次录入写回去");
        assert!(test_seams::notices().iter().any(|n| n.contains("作废")));
    }

    /// N2：启动日志里那份配置不带口令规则原文。
    #[test]
    fn startup_config_log_redacts_the_rule() {
        let mut cfg = config::Config {
            voiceprint_rule: Some("木头做的物体 + 两位数字".into()),
            ..config::Config::default()
        };
        let line = format!("{:?}", config_for_log(&cfg));
        assert!(!line.contains("木头做的物体"), "规则原文进了日志: {line}");
        assert!(line.contains("已设置"));
        cfg.voiceprint_rule = None;
        assert!(format!("{:?}", config_for_log(&cfg)).contains("voiceprint_rule: None"));
    }

    // ---------------------------------------------- 声纹场景的自动开麦（录入 / 验证一次 / 口令确认）

    /// 自动开的麦录完一段：和 `vp_turn` 一样走 `finish_recorded`，多带端点检测的摘要。
    fn vp_auto_turn(store: &store::Store, secs: f32, asr: &FixedAsr, done: voiceprint::automic::Done) -> State {
        assert_eq!(config::get().talk_mode, config::TalkMode::InputMethod, "测试不许进对话模式（会出声）");
        let gate = gate_snapshot();
        let mut session = store.begin().unwrap();
        let n = (secs * 16_000.0) as usize;
        let pcm: Vec<i16> = (0..n).map(|i| ((i as f32 * 0.05).sin() * 3000.0) as i16).collect();
        session.write(&pcm).unwrap();
        finish_recorded(session, Instant::now(), asr::AsrLang::Auto, Instant::now(), gate, store, asr, Some(done))
            .unwrap()
    }

    fn auto_done(
        purpose: voiceprint::automic::Purpose,
        reason: Option<voiceprint::automic::StopReason>,
        speech_secs: f32,
    ) -> voiceprint::automic::Done {
        voiceprint::automic::Done {
            purpose,
            reason,
            heard_speech: speech_secs > 0.0,
            speech_secs,
            onset_secs: (speech_secs > 0.0).then_some(0.0),
        }
    }

    fn last_notice() -> String {
        test_seams::notices().last().cloned().unwrap_or_default()
    }

    fn raw_count(store: &store::Store) -> usize {
        std::fs::read_dir(store.root().join("raw/audio"))
            .map(|it| it.flatten().filter(|e| e.path().is_file()).count())
            .unwrap_or(0)
    }

    /// 自动开的麦里任何一下按键都是「停」（含双击）；按键开的麦行为不变。
    #[test]
    fn a_key_press_during_auto_recording_always_stops_it() {
        use hotkey::{Intent, Signal, TapKind};
        let sigs = [Signal::ManualToggle, Signal::Tap(TapKind::Single), Signal::Tap(TapKind::Double)];
        for s in sigs {
            assert_eq!(key_intent(s, true, true), Intent::End, "自动录音中按 {s:?}：停");
            for rec in [false, true] {
                assert_eq!(key_intent(s, rec, false), hotkey::intent(s, rec), "按键开的麦：原样");
            }
        }
        assert_eq!(
            key_intent(Signal::Tap(TapKind::Double), true, false),
            Intent::SwitchToConversation,
            "按键开的麦里双击仍只切模式"
        );
    }

    /// 录入：一段收下 → 念下一段并请求自动开麦；有效语音太短 → 重录这一段（最多 2 次），
    /// 第三次还短 → 结束本次录入并提示。样本轮次一律不上屏、不落库。
    #[test]
    fn auto_enroll_moves_to_the_next_segment_and_retries_short_ones() {
        use voiceprint::automic::{pending, Purpose, StopReason};
        let (_g, store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let gen = voiceprint::session::start_enroll();
        let eos = Some(StopReason::EndOfSpeech);

        vp_auto_turn(&store, 3.0, &asr_says("随便说一句话"), auto_done(Purpose::Enroll { gen, retries: 0 }, eos, 2.0));
        assert_eq!(voiceprint::session::enroll_count(gen), Some(1));
        assert_eq!(last_notice(), "第二段，请说话");
        assert_eq!(pending(), Some(Purpose::Enroll { gen, retries: 0 }), "念完下一段的提示就自动开麦");
        assert_swallowed(&store);

        // 整段 3 s，但端点检测量出的有效语音只有 1 s：不收，重录这一段
        vp_auto_turn(&store, 3.0, &asr_says("嗯"), auto_done(Purpose::Enroll { gen, retries: 0 }, eos, 1.0));
        assert_eq!(voiceprint::session::enroll_count(gen), Some(1), "太短的不收");
        assert_eq!(last_notice(), "这句太短，请再说一遍第二段");
        assert_eq!(pending(), Some(Purpose::Enroll { gen, retries: 1 }));
        vp_auto_turn(&store, 3.0, &asr_says("嗯"), auto_done(Purpose::Enroll { gen, retries: 1 }, eos, 1.0));
        assert_eq!(pending(), Some(Purpose::Enroll { gen, retries: 2 }));

        // 重录 2 次之后还短：结束本次录入，不再自动开麦
        voiceprint::automic::cancel();
        vp_auto_turn(&store, 3.0, &asr_says("嗯"), auto_done(Purpose::Enroll { gen, retries: 2 }, eos, 1.0));
        assert!(last_notice().contains("这次录入先结束"), "{}", last_notice());
        assert_eq!(pending(), None);
        assert_eq!(voiceprint::session::current_kind(), voiceprint::session::IntentKind::None);
        assert_swallowed(&store);
    }

    /// 录入时一直没开口（5 s 停）：raw 照常提交，按「太短」重录这一段，不转写。
    #[test]
    fn auto_enroll_with_no_speech_asks_again_without_transcribing() {
        use voiceprint::automic::{pending, Purpose, StopReason};
        let (_g, store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let gen = voiceprint::session::start_enroll();
        let asr = FixedAsr { text: "不该被调用", hook: Box::new(|| panic!("没开口的自动录音不许转写")) };
        vp_auto_turn(&store, 5.0, &asr, auto_done(Purpose::Enroll { gen, retries: 0 }, Some(StopReason::NoSpeech), 0.0));
        assert_eq!(raw_count(&store), 1, "raw 照常落盘");
        assert_eq!(voiceprint::session::enroll_count(gen), Some(0));
        assert_eq!(last_notice(), "没听到说话，请再说一遍第一段");
        assert_eq!(pending(), Some(Purpose::Enroll { gen, retries: 1 }));
        assert_swallowed(&store);
    }

    /// 验证一次时一直没开口：结束这次验证（意图清掉），不验证。
    #[test]
    fn auto_verify_once_with_no_speech_ends_the_verify() {
        use voiceprint::automic::{Purpose, StopReason};
        let (_g, store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let calls = fake_verifier(passed);
        let gen = voiceprint::session::start_verify_once();
        vp_auto_turn(&store, 5.0, &asr_says(""), auto_done(Purpose::VerifyOnce { gen }, Some(StopReason::NoSpeech), 0.0));
        assert_eq!(calls.get(), 0);
        assert_eq!(voiceprint::session::current_kind(), voiceprint::session::IntentKind::None);
        assert_eq!(last_notice(), "没听到说话，这次验证结束了");
        assert_eq!(voiceprint::automic::pending(), None);
    }

    /// 口令确认：开关开着时，待确认（本地 / 宿主）问完就念「请说口令确认」并请求自动开麦；
    /// 开关关着什么都不多做。自动录音没开口：不验证、不执行，待确认保留。
    #[test]
    fn passphrase_auto_listen_follows_the_switch_and_silence_keeps_the_pending() {
        use voiceprint::automic::{pending, Purpose, StopReason};
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));

        // 开关关着：问完不多念、不开麦
        {
            let _c = with_cfg(|c| c.voiceprint_confirm = false);
            assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
            assert_eq!(pending(), None);
            assert!(test_seams::notices().is_empty());
            drop_pending("下一段");
        }

        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
        assert_eq!(last_notice(), "请说口令确认");
        let target = current_pending_target().expect("有待确认");
        assert!(matches!(target, voiceprint::automic::Target::Local(_)));
        let pp = Purpose::Passphrase { target };
        assert_eq!(pending(), Some(pp), "请求带着这一条待确认的身份");
        assert!(auto_mic_still_wanted(pp));
        voiceprint::automic::cancel();

        let calls = fake_verifier(passed);
        vp_auto_turn(&store, 5.0, &asr_says("木头桌子27"), auto_done(pp, Some(StopReason::NoSpeech), 0.0));
        assert_eq!(calls.get(), 0, "没开口：不验证");
        assert_eq!(hits_after_settle(&hits), 0);
        assert!(has_pending(), "待确认保留到过期");
        assert_eq!(pending(), None, "不再自动开第二次");
        assert_swallowed(&store);
        drop_pending("测试结束");
        assert!(!auto_mic_still_wanted(pp), "待确认没了：不开麦");

        // 宿主 proposal 等确认：同样念并请求自动开麦
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        test_seams::NOTICES.with(|n| n.borrow_mut().clear());
        assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
        assert!(host::has_awaiting());
        assert_eq!(last_notice(), "请说口令确认");
        let host_pp = Purpose::Passphrase { target: voiceprint::automic::Target::Host(host::awaiting_seq().unwrap()) };
        assert_eq!(pending(), Some(host_pp));
        assert!(auto_mic_still_wanted(host_pp));
        host::detach(&cfg);
    }

    /// High 2：自动录音停下之后的按键（同一下的余波、双击的第二下）当「停」吃掉，
    /// 不开新录音、不切模式；过了窗口才恢复正常。按键开的麦不受影响。
    #[test]
    fn keys_right_after_an_auto_stop_are_swallowed_two_press_sequences() {
        use hotkey::{Intent, Signal, TapKind};
        let single = Signal::Tap(TapKind::Single);
        let double = Signal::Tap(TapKind::Double);
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);

        // ① 端点检测先停了（t0），用户随后双击：两下都吃掉
        assert_eq!(route_key(single, false, false, Some(t0), ms(100)), None);
        assert_eq!(route_key(double, false, false, Some(t0), ms(400)), None, "双击第二下也不开对话录音");
        // ② 用户在自动录音里双击：第一下停，第二下到时已空闲 → 吃掉
        assert_eq!(route_key(single, true, true, None, t0), Some(Intent::End));
        assert_eq!(route_key(double, false, false, Some(ms(50)), ms(300)), None);
        // 过了窗口：正常开始
        assert_eq!(
            route_key(single, false, false, Some(t0), ms(700)),
            Some(Intent::Begin { set_conversation: Some(false) })
        );
        // 从没有自动录音：照旧
        assert_eq!(route_key(double, false, false, None, t0), Some(Intent::Begin { set_conversation: Some(true) }));
        assert_eq!(route_key(double, true, false, None, t0), Some(Intent::SwitchToConversation));
    }

    /// High 3：自动开的麦很短（开麦后马上按键停）也绝不当短按确认——开关关着、有待确认时也不执行。
    #[test]
    fn a_very_short_auto_recording_is_never_a_keypress_confirm() {
        use voiceprint::automic::{Purpose, Target};
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
        let gen = voiceprint::session::start_verify_once();
        let calls = fake_verifier(passed);
        vp_auto_turn(&store, 0.1, &asr_says(""), auto_done(Purpose::VerifyOnce { gen }, None, 0.0));
        assert_eq!(hits_after_settle(&hits), 0, "自动录音的按键停止不是确认");
        assert!(has_pending(), "待确认原样留着");
        assert_eq!(calls.get(), 0);
        // 口令那一条也一样：0.1 s、开关关着也不执行
        let pp = Purpose::Passphrase { target: current_pending_target().unwrap() };
        assert!(matches!(pp, Purpose::Passphrase { target: Target::Local(_) }));
        vp_auto_turn(&store, 0.1, &asr_says(""), auto_done(pp, None, 0.0));
        assert_eq!(hits_after_settle(&hits), 0);
        assert!(has_pending());
        drop_pending("测试结束");
    }

    /// High 4：口令请求带着那一条待确认的身份——换成另一条后不开麦；录完口令时换了，不确认新的那条。
    #[test]
    fn a_passphrase_for_a_replaced_pending_confirms_nothing() {
        use voiceprint::automic::{Purpose, StopReason};
        let (_g, store, cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = true);
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        let old = Purpose::Passphrase { target: current_pending_target().unwrap() };
        assert!(auto_mic_still_wanted(old));
        // 等开麦期间来了另一条待确认
        run_command_turn(&store, &cfg, "记到钩子 买面包", HASH);
        assert!(!auto_mic_still_wanted(old), "换了一条：旧请求不开麦");
        let new = Purpose::Passphrase { target: current_pending_target().unwrap() };
        assert_ne!(old, new);
        assert!(auto_mic_still_wanted(new));

        // 已经录到了冲着旧那条去的口令：截下，不验证、不执行新那条
        let calls = fake_verifier(passed);
        vp_auto_turn(&store, 3.0, &asr_says("木头桌子27"), auto_done(old, Some(StopReason::EndOfSpeech), 2.0));
        assert_eq!(calls.get(), 0);
        assert_eq!(hits_after_settle(&hits), 0, "旧口令不确认新的那条");
        assert!(has_pending(), "新那条还在");
        assert_eq!(last_notice(), "刚才那条已经换了，这次什么都没执行");
        assert_swallowed(&store);

        // 验证期间被换掉：通过了也不执行
        let cfg2 = cfg.clone();
        let store2 = store::Store::open(store.root()).unwrap();
        test_seams::set_verify(move |_| {
            run_command_turn(&store2, &cfg2, "记到钩子 买咖啡", HASH);
            passed()
        });
        vp_auto_turn(&store, 3.0, &asr_says("木头桌子27"), auto_done(new, Some(StopReason::EndOfSpeech), 2.0));
        assert_eq!(hits_after_settle(&hits), 0, "验证期间换了一条：不执行");
        assert!(has_pending());

        // 对照：同一条照常确认
        let cur = Purpose::Passphrase { target: current_pending_target().unwrap() };
        fake_verifier(passed);
        vp_auto_turn(&store, 3.0, &asr_says("木头桌子27"), auto_done(cur, Some(StopReason::EndOfSpeech), 2.0));
        assert_eq!(hits_after_settle(&hits), 1, "是同一条：照常确认执行一次");
    }

    /// Medium 5：交给声纹（与 ASR）的那份从开口前 100 ms 起，raw 落盘保留全段；临时文件用完即删。
    #[test]
    fn auto_enroll_sample_is_trimmed_before_the_onset_but_raw_is_whole() {
        use voiceprint::automic::{Purpose, StopReason};
        let (_g, store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let gen = voiceprint::session::start_enroll();
        let mut done = auto_done(Purpose::Enroll { gen, retries: 0 }, Some(StopReason::EndOfSpeech), 2.0);
        done.onset_secs = Some(1.0);
        vp_auto_turn(&store, 4.0, &asr_says("随便说一句话"), done);
        let raw: Vec<_> = std::fs::read_dir(store.root().join("raw/audio"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "wav"))
            .collect();
        assert_eq!(raw.len(), 1);
        let whole = voiceprint::wav::read_wav_16k(raw[0].path()).unwrap();
        assert_eq!(whole.len(), 64_000, "raw 保留全段 4 s");
        voiceprint::session::push_sample(gen, vec![]); // 占位，便于取出收下的那段
        let collected = voiceprint::session::take_collected(gen).unwrap();
        assert_eq!(collected[0].len(), 64_000 - 14_400, "样本从 0.9 s 起");
        let trim_dir = store.root().join("derived/.auto-trim");
        let left = std::fs::read_dir(&trim_dir).map(|it| it.count()).unwrap_or(0);
        assert_eq!(left, 0, "裁出来的临时 wav 用完即删");
    }

    /// 开麦那一刻再核对一次：意图换了代 / 已结束，就不开。
    #[test]
    fn auto_mic_is_opened_only_for_the_current_intent() {
        use voiceprint::automic::Purpose;
        let (_g, _store, _cfg) = setup();
        let _s = voiceprint::session::test_guard();
        let _c = with_cfg(|c| c.voiceprint_confirm = false);
        let gen = voiceprint::session::start_enroll();
        assert!(auto_mic_still_wanted(Purpose::Enroll { gen, retries: 0 }));
        assert!(!auto_mic_still_wanted(Purpose::VerifyOnce { gen }));
        let gen2 = voiceprint::session::start_verify_once();
        assert!(!auto_mic_still_wanted(Purpose::Enroll { gen, retries: 0 }), "录入已被新意图顶掉");
        assert!(auto_mic_still_wanted(Purpose::VerifyOnce { gen: gen2 }));
        voiceprint::session::clear_intent();
        assert!(!auto_mic_still_wanted(Purpose::VerifyOnce { gen: gen2 }));
    }

    /// 本机计数监听：每个连进来的 TCP 连接 +1（http_post 一旦被本地执行就会连过来）。
    fn counting_listener() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", l.local_addr().unwrap());
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        std::thread::spawn(move || {
            for _ in l.incoming().flatten() {
                n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        (url, n)
    }

    fn write_commands(store: &store::Store, json: &str) {
        std::fs::write(commands::path_in(store.root()), json).unwrap();
    }

    fn hook_table(url: &str) -> String {
        format!(
            r#"[{{"phrase":"记到钩子","action":{{"type":"http_post","url":"{url}","body":"{{\"t\":\"{{rest}}\"}}"}}}}]"#
        )
    }

    /// P3 验收一：拒绝 / 作废 / 被顶掉 / 确认——本地**一次**都不执行（执行方只有宿主）。
    /// 同时验收二：confirm_reply 指向的就是宿主收到的那条 proposal（同一个 event_id），
    /// 且 proposal 里的 action / prompt 与指令表同源。
    #[test]
    fn p3_reject_runs_nothing_and_confirm_points_at_the_same_proposal() {
        let (_g, store, cfg) = setup();
        let (url, hits) = counting_listener();
        write_commands(&store, &hook_table(&url));
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());

        // 1) 否定 → reject
        assert!(matches!(run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH), CommandTurn::Asked));
        assert!(matches!(run_command_turn(&store, &cfg, "不要", HASH), CommandTurn::Handled));
        // 2) 别的话 → reject
        run_command_turn(&store, &cfg, "记到钩子 买牛奶", HASH);
        run_command_turn(&store, &cfg, "今天天气怎么样", HASH);
        // 3) 紧接着说另一条指令：先当「别的话」reject 旧的，再提新的
        run_command_turn(&store, &cfg, "记到钩子 一", HASH);
        run_command_turn(&store, &cfg, "记到钩子 二", HASH);
        // 4) 确认最后一条
        run_command_turn(&store, &cfg, "确认", HASH);

        let props = events_of(&fake, "proposal");
        let replies = events_of(&fake, "confirm_reply");
        assert_eq!(props.len(), 4);
        let rs: Vec<(&str, &serde_json::Value)> = replies
            .iter()
            .map(|r| (r["payload"]["reply"].as_str().unwrap(), &r["payload"]["proposal_event_id"]))
            .collect();
        assert_eq!(
            rs.iter().map(|r| r.0).collect::<Vec<_>>(),
            ["reject", "reject", "reject", "confirm"]
        );
        // 同源：每条答复指向某条真实 proposal；confirm 指向「二」
        assert_eq!(*rs[0].1, props[0]["event_id"]);
        assert_eq!(*rs[1].1, props[1]["event_id"]);
        assert_eq!(*rs[2].1, props[2]["event_id"], "旧 proposal 收到 reject，再提新的");
        assert_eq!(*rs[3].1, props[3]["event_id"]);
        let p = &props[3]["payload"];
        assert_eq!(p["rest"], "二");
        assert_eq!(p["action"]["type"], "http_post");
        assert_eq!(p["action"]["url"], url.as_str(), "载荷里的动作就是指令表里那条");
        assert_eq!(p["needs_confirm"], true);
        assert!(p["prompt"].as_str().unwrap().contains('二'), "确认问句与槽位同源");

        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "AgentEar 本地零执行");
        host::detach(&cfg);
    }

    /// P3 验收三：超出支持范围的 action type 在 AgentEar 侧安全拒绝——
    /// 整张表被拒、不发 proposal、不执行、这一轮当普通输入。
    #[test]
    fn p3_unsupported_action_type_is_refused_safely() {
        let (_g, store, cfg) = setup();
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        for bad in [
            r#"[{"phrase":"跑一下","action":{"type":"shell","cmd":"touch /tmp/p3-pwned"}}]"#,
            r#"[{"phrase":"跑一下","action":{"type":"builtin","name":"rm_rf","value":"x"}}]"#,
            r#"[{"phrase":"跑一下","action":{"type":"open_url","url":"file:///etc/passwd"}}]"#,
        ] {
            write_commands(&store, bad);
            let turn = run_command_turn(&store, &cfg, "跑一下 东西", HASH);
            assert!(matches!(turn, CommandTurn::NotMine), "{bad}");
        }
        assert!(events_of(&fake, "proposal").is_empty());
        assert!(!host::has_awaiting());
        assert!(!std::path::Path::new("/tmp/p3-pwned").exists());
        host::detach(&cfg);
    }

    /// 过期的待确认：宿主收到 reject，之后的「确认」不再被当成答复。
    #[test]
    fn p3_expired_awaiting_tells_the_host_reject() {
        let (_g, _store, cfg) = setup();
        let fake = Arc::new(host::FakeHost::new());
        host::attach(fake.clone());
        host::await_confirm("evt_old".into(), Duration::from_millis(0));
        std::thread::sleep(Duration::from_millis(20));
        assert!(host::take_awaiting().is_none());
        // 到点定时线程（FU-28）可能已经把槽取走、但还没把 reject 发出去（被系统切走了）：
        // 此刻立刻数事件会偶发数到 0（#142 的 merge queue 上红过一次）。最多等 3 秒等它到。
        let mut r = events_of(&fake, "confirm_reply");
        for _ in 0..60 {
            if !r.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            r = events_of(&fake, "confirm_reply");
        }
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["payload"]["reply"], "reject");
        assert_eq!(r[0]["payload"]["proposal_event_id"], "evt_old");
        // 被顶掉的也要告诉宿主
        host::await_confirm("evt_a".into(), Duration::from_secs(30));
        host::await_confirm("evt_b".into(), Duration::from_secs(30));
        let r = events_of(&fake, "confirm_reply");
        assert_eq!(r.len(), 2);
        assert_eq!(r[1]["payload"]["proposal_event_id"], "evt_a");
        assert_eq!(r[1]["payload"]["reply"], "reject");
        assert_eq!(host::take_awaiting().as_deref(), Some("evt_b"));
        host::detach(&cfg);
    }

    /// 独立版对照：同一句话走原来的本地待确认，宿主一个事件都收不到。
    #[test]
    fn standalone_keeps_the_local_confirmation() {
        let (_g, store, cfg) = setup();
        let turn = run_command_turn(&store, &cfg, "发邮件给 a@b.com 讨论 AEC", HASH);
        assert!(matches!(turn, CommandTurn::Asked));
        assert!(has_pending(), "独立版行为不变：本地待确认");
        assert!(!host::has_awaiting());
        drop_pending("测试结束");
    }

    /// 附着时一轮对话报给宿主的事件：转写 → 想 → 失败（宿主超时），全部合法。
    /// 宿主错误不走本机的 say 提示，所以这条测试不出声。
    #[test]
    fn a_failed_attached_turn_reports_transcript_error_and_failed() {
        let (_g, _store, mut cfg) = setup();
        cfg.talk_mode = config::TalkMode::Conversation;
        let fake = Arc::new(host::FakeHost::new());
        fake.push_reply(Err(host::HostError::new("timeout", "宿主太慢", true)));
        host::attach(fake.clone());
        let meta = TurnMeta {
            content_hash: Some(HASH.into()),
            asr_lang: Some("zh".into()),
        };
        answer_out_loud(&cfg, "今天天气怎么样？", talk::TalkLang::Zh, Some(&meta));
        assert!(host::flush(Duration::from_secs(2)));
        let evs = fake.events();
        let kinds: Vec<String> = evs
            .iter()
            .map(|e| {
                let p = &e["payload"];
                match e["type"].as_str().unwrap() {
                    "turn" => format!("turn:{}", p["phase"].as_str().unwrap()),
                    "error" => format!("error:{}", p["code"].as_str().unwrap()),
                    t => t.to_string(),
                }
            })
            .collect();
        assert_eq!(kinds, ["transcript", "turn:thinking", "error:timeout", "turn:failed"]);
        let t = &evs[0]["payload"];
        assert_eq!(t["lang"], "zh-CN");
        assert_eq!(t["content_hash"], HASH);
        assert_eq!(fake.requests.lock().unwrap().len(), 1, "推理经宿主");
        host::detach(&cfg);
    }

    #[test]
    fn a_timed_attached_turn_reports_timings_on_the_closing_turn_event() {
        let (_g, _store, mut cfg) = setup();
        let _tg = timings::test_guard();
        cfg.talk_mode = config::TalkMode::Conversation;
        let fake = Arc::new(host::FakeHost::new());
        fake.push_reply(Err(host::HostError::new("timeout", "宿主太慢", true)));
        host::attach(fake.clone());
        // 与守护进程 `finish()` 同一个顺序：松键开表 → ASR 完成打点 → 回答
        timings::begin_at(Instant::now(), "conversation", Some(1500), "builtin");
        timings::mark(timings::Stage::AsrDone);
        answer_out_loud(&cfg, "今天天气怎么样？", talk::TalkLang::Zh, None);
        assert!(host::flush(Duration::from_secs(2)));
        let closing = events_of(&fake, "turn")
            .into_iter()
            .find(|e| e["payload"]["phase"] == "failed")
            .expect("失败的一轮要有 turn:failed");
        let t = &closing["payload"]["timings"];
        assert!(t.is_object(), "收尾的 turn 事件要带分段耗时：{closing}");
        assert_eq!(t["llm_via"], "agent24", "附着时推理经宿主");
        assert_eq!(t["record_ms"], 1500);
        assert!(t["asr_ms"].is_u64());
        assert!(t["total_ms"].is_u64());
        assert!(t.get("to_first_audio_ms").is_none(), "没出声就不能有首声耗时");
        // 这一轮已经收过表，不能再收第二次
        assert!(timings::finish("ok").is_none());
        host::detach(&cfg);
    }

    #[test]
    fn sandboxed_data_root_stays_in_the_container() {
        let home = std::path::Path::new("/Users/example");
        assert_eq!(
            resolve_data_root(None, None, home),
            home.join(".agentear"),
            "没开沙箱时仍用原来的数据目录"
        );
        assert_eq!(
            resolve_data_root(Some(""), Some(""), home),
            home.join(".agentear"),
            "空字符串等于没设"
        );
        assert_eq!(
            resolve_data_root(None, Some("ai.idoris.agentear"), home),
            home.join("Library/Containers/ai.idoris.agentear/Data/.agentear")
        );
        // HOME 已经是容器目录时不能再嵌套一层
        let in_container = home.join("Library/Containers/ai.idoris.agentear/Data");
        assert_eq!(
            resolve_data_root(None, Some("ai.idoris.agentear"), &in_container),
            in_container.join(".agentear")
        );
        assert_eq!(
            resolve_data_root(Some("/tmp/override"), Some("ai.idoris.agentear"), home),
            std::path::PathBuf::from("/tmp/override"),
            "显式数据目录优先于沙箱容器"
        );
    }

    #[test]
    fn text_only_subcommands_skip_the_asr_check() {
        let a = |v: &[&str]| std::iter::once("agentear").chain(v.iter().copied()).map(String::from).collect::<Vec<_>>();
        assert!(needs_asr_preflight(&a(&[])), "守护进程必须先检查");
        assert!(needs_asr_preflight(&a(&["--transcribe", "x.wav"])));
        assert!(needs_asr_preflight(&a(&["--talk-turn", "x.wav", "--host", "fake"])));
        assert!(!needs_asr_preflight(&a(&["--match-command", "搜索 x", "--json"])), "宿主契约入口不依赖 ASR");
        assert!(!needs_asr_preflight(&a(&["--run-command", "x", "--host", "fake"])));
        assert!(!needs_asr_preflight(&a(&["--say", "你好"])));
        assert!(needs_asr_preflight(&a(&["--commands", "--add-command-wav", "x.wav"])), "混了会转写的：保守，照样检查");
        assert!(
            !needs_asr_preflight(&a(&["--diagnose"])),
            "diagnose 要能在模型缺失时也跑到完整报告"
        );
        assert!(
            !needs_asr_preflight(&a(&["--fetch-thai"])),
            "预下载泰语模型不该被 SenseVoice 缺失挡住"
        );
    }

    /// 测试用的 linger：未设 / 非法 = 0（行为不变），上限 120。
    #[test]
    fn a3_linger_defaults_to_zero_and_is_capped() {
        assert_eq!(parse_linger(None), 0);
        assert_eq!(parse_linger(Some("")), 0);
        assert_eq!(parse_linger(Some("abc")), 0);
        assert_eq!(parse_linger(Some("-3")), 0);
        assert_eq!(parse_linger(Some(" 20 ")), 20);
        assert_eq!(parse_linger(Some("9999")), 120);
    }

    #[test]
    fn turn_errors_map_to_the_closed_set() {
        let host_err = anyhow::Error::new(host::HostError::new("timeout", "慢", true));
        assert_eq!(turn_error(&host_err).kind, "timeout");
        let wrapped = anyhow::Error::new(host::HostError::new("privacy_denied", "x", false)).context("通话失败");
        assert_eq!(turn_error(&wrapped).kind, "privacy_denied", "被 context 包一层也认得出");
        assert_eq!(turn_error(&anyhow::anyhow!("TTS 边车请求失败")).kind, "tts_unavailable");
        assert_eq!(turn_error(&anyhow::anyhow!("别的")).kind, "internal");
    }

    /// 守护进程只放行类型化的「模型对未就绪」；其他 preflight 错误必须仍然致命，
    /// 即使文案里恰好出现「尚未准备」也不行（不靠字符串猜）。
    #[test]
    fn only_typed_model_pair_error_is_tolerated_by_daemon() {
        assert!(is_model_pair_not_ready(&anyhow::Error::new(
            asr::ModelPairNotReady
        )));
        assert!(is_model_pair_not_ready(
            &anyhow::Error::new(asr::ModelPairNotReady).context("包了一层上下文")
        ));
        for msg in [
            "识别模型尚未准备",
            "`speech transcribe` 不认 --context",
            "内置 ASR 不可用",
        ] {
            assert!(!is_model_pair_not_ready(&anyhow::anyhow!(msg)));
        }
    }

    /// 探测线程卡住时 `probe_with_timeout` 必须按时返回 `Err(ProbeFail::TimedOut)`，不能跟着卡（FU-22）。
    #[test]
    fn probe_with_timeout_gives_up_on_a_hung_probe() {
        let t = std::time::Instant::now();
        let r = probe_with_timeout(std::time::Duration::from_millis(100), || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            1
        });
        assert_eq!(r, Err(ProbeFail::TimedOut));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(probe_with_timeout(std::time::Duration::from_secs(5), || 7), Ok(7));
        // 探测 panic 要报 Panicked，不能当成「卡住」
        let r: Result<i32, ProbeFail> =
            probe_with_timeout(std::time::Duration::from_secs(5), || panic!("boom"));
        assert_eq!(r, Err(ProbeFail::Panicked));
    }

    /// `--diagnose`/`--fetch-thai` 跳过 preflight，但仍参与 Qwen3 恢复判定。
    #[test]
    fn diagnose_and_fetch_thai_still_reconcile_backend() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(reconciles_asr_backend(&a(&["agentear", "--diagnose"])));
        assert!(reconciles_asr_backend(&a(&["agentear", "--fetch-thai"])));
        let other = a(&["agentear", "--match-command", "x"]);
        assert!(!reconciles_asr_backend(&other));
        assert!(!needs_asr_preflight(&a(&["agentear", "--diagnose"])));
    }
}

/// B-1：双击热键每次都翻转模式，但助手 conversation_id 只在附着 / 断开时换，
/// 不随模式切换换。
// MAS（`app-store` 功能）没有对话模式：`mas::apply_limits` 强制 talk_mode=InputMethod，
// 依赖对话模式的这个模块整体不在该构建下编译。
#[cfg(all(test, not(feature = "app-store")))]
mod conversation_id_lifecycle_tests {
    use super::*;
    use std::sync::Arc;

    /// 照 `main` 循环里那段派发（`hotkey::intent` → `set_mode`）执行一个手势。
    fn press(signal: hotkey::Signal, recording: &mut bool) {
        match hotkey::intent(signal, *recording) {
            hotkey::Intent::SwitchToConversation => set_mode(config::TalkMode::Conversation),
            hotkey::Intent::End => *recording = false,
            hotkey::Intent::Begin { set_conversation } => {
                *recording = true;
                if let Some(c) = set_conversation {
                    set_mode(if c { config::TalkMode::Conversation } else { config::TalkMode::InputMethod });
                }
            }
        }
    }

    #[test]
    fn mode_flips_from_double_taps_keep_the_conversation_id() {
        let _g = host::test_guard();
        let fake = Arc::new(host::FakeHost::new());
        fake.grant_assistant(true);
        host::attach(fake.clone());
        let id = host::conversation_id();
        config::update(|c| c.talk_mode = config::TalkMode::InputMethod);
        let double = hotkey::Signal::Tap(hotkey::TapKind::Double);
        let single = hotkey::Signal::Tap(hotkey::TapKind::Single);
        let mut rec = false;
        // 双击进对话：第一下是单击（切输入法、开始录），第二下在录音中 → 切对话。
        press(single, &mut rec);
        assert_eq!(config::get().talk_mode, config::TalkMode::InputMethod);
        press(double, &mut rec);
        assert_eq!(config::get().talk_mode, config::TalkMode::Conversation);
        assert_eq!(host::conversation_id(), id, "第一次双击后 id 不变");
        press(single, &mut rec); // 结束这一段
        // 再来一次双击
        press(single, &mut rec);
        assert_eq!(config::get().talk_mode, config::TalkMode::InputMethod, "第一下又把模式切回输入法");
        press(double, &mut rec);
        assert_eq!(config::get().talk_mode, config::TalkMode::Conversation);
        assert_eq!(host::conversation_id(), id, "连续两次双击 id 仍不变");
        // 单次 Begin{双击, 未录音} 也不换
        press(single, &mut rec);
        press(double, &mut rec);
        assert_eq!(host::conversation_id(), id);
        // 断开 / 重新附着才换
        host::detach(&config::get());
        assert_ne!(host::conversation_id(), id, "断开后换新");
        let id2 = host::conversation_id();
        host::attach(fake);
        assert_ne!(host::conversation_id(), id2, "重新附着换新");
        host::detach(&config::get());
    }
}

/// `early_cli`：`--mas-probe-run` 之后的参数是转发给子进程的，不归本程序的白名单管。
#[cfg(test)]
mod early_cli_tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn mas_probe_run_forwards_args_unchecked() {
        assert_eq!(early_cli(&a(&["agentear", "--mas-probe-run", "/usr/bin/echo", "--nonsense"])), None);
        // 其后的 --version/--help 也属于子进程
        assert_eq!(early_cli(&a(&["agentear", "--mas-probe-run", "/bin/x", "--version", "-h"])), None);
    }

    #[test]
    fn flags_before_mas_probe_run_are_still_checked() {
        assert_eq!(early_cli(&a(&["agentear", "--bogus", "--mas-probe-run", "/bin/x"])), Some(2));
        assert_eq!(early_cli(&a(&["agentear", "--version", "--mas-probe-run", "/bin/x"])), Some(0));
    }
}

#[cfg(test)]
mod prompt_fallback_tests {
    use super::*;

    struct Fake(&'static str);
    impl talk::TtsEngine for Fake {
        fn name(&self) -> &'static str {
            self.0
        }
        fn synthesize(&self, _text: &str, _lang: talk::TalkLang) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("fake")
        }
    }

    fn engines_with(name: &'static str) -> talk::Engines {
        let mut e = talk::Engines::from_config(&config::Config::default());
        e.tts = std::sync::Arc::new(Fake(name));
        e
    }

    fn fallbacks() -> Vec<std::sync::Arc<dyn talk::TtsEngine>> {
        vec![std::sync::Arc::new(Fake("melo")), std::sync::Arc::new(Fake("say"))]
    }

    /// 配置的 TTS（VoxCPM2 边车）没起时，提示改用 MeloTTS 念；两者都不行才轮到 say。
    #[test]
    fn prompt_falls_back_in_order_and_stops_at_the_first_that_works() {
        let mut tried = Vec::new();
        let mut e = engines_with("http");
        let used = speak_with_fallbacks(&mut e, fallbacks(), |e| {
            tried.push(e.tts.name());
            if e.tts.name() == "melo" { Ok(()) } else { anyhow::bail!("down") }
        });
        assert_eq!(used, Some("melo"));
        assert_eq!(tried, ["http", "melo"]);

        let mut tried = Vec::new();
        let mut e = engines_with("http");
        let used = speak_with_fallbacks(&mut e, fallbacks(), |e| {
            tried.push(e.tts.name());
            if e.tts.name() == "say" { Ok(()) } else { anyhow::bail!("down") }
        });
        assert_eq!(used, Some("say"));
        assert_eq!(tried, ["http", "melo", "say"]);
    }

    #[test]
    fn configured_tts_working_means_no_fallback_and_all_failing_returns_none() {
        let mut tried = Vec::new();
        let mut e = engines_with("http");
        assert_eq!(speak_with_fallbacks(&mut e, fallbacks(), |e| { tried.push(e.tts.name()); Ok(()) }), Some("http"));
        assert_eq!(tried, ["http"]);
        let mut e = engines_with("http");
        assert_eq!(speak_with_fallbacks(&mut e, fallbacks(), |_| anyhow::bail!("down")), None);
    }
}
