# CLAUDE.md

AgentEar：全本地的「语音 → 文字 → AI 工作流」macOS 守护进程（Rust）+ Python 语音边车。录音和转写**不经过任何第三方服务器**。

> **本文件只放每个会话都要知道的东西。** 完整的版本历史、实测数字、踩坑记录在
> **[`docs/agent/knowledge.md`](docs/agent/knowledge.md)**（约 10 万字节，**按需 `grep -n` 找节再读那一段，不要整份读**）。
> 改到某个模块前，先在那里搜模块名 / 配置键 / 版本号。新的踩坑记录写进那里，这里只加一行指针。

## 当前状态

**v0.39.0**：接入 Agent24 模块加载标准——清单声明 `speech-out`、新旧播报信封都收、每轮加发 `module.timing/1`（#181）。只对着假内核验过，没和真 Agent24 联调；旧信封等 Agent24 通知后再删。
上一版 v0.38.0：方言档固定用「清亮女声」克隆 + cfg 3（#178），缓存路径下的方言味道待人耳确认；只有方言女声。
历次版本见 `docs/releases/v0.x.y-notes.md`（权威源是 GitHub release）与 `docs/agent/progress.md`。

还没经过真机 / 人耳验收、**不许写成「已验证」**的：方言 9B 边车的真实下载 / 拉起 / 回收（v0.37.0）、方言地道程度、
声纹口令的菜单与物理按键（v0.31–0.33）、设置窗口真实点击、推键打断的完整端到端延迟、翻译输入的物理按键。

## 硬约束（不要重开讨论）

**流程**
- 所有改动走 PR，由 PR-Daemon（GitHub 账号 clestons）评审；APPROVED + CI 绿 → merge queue（GraphQL `enqueuePullRequest`）。
  批准后不再推 commit。在 worktree 里开发；`.pilot.yml` 把 `release` / `hotfix` 前缀列为受保护（git-guard 会拒），所以发版 PR 分支用 `chore/release-*`，经 PR 合进 main 再打 tag。细节见 `docs/dev-setup.md`。
- **公开发布必须 Developer ID 签名 + 公证 + staple + `spctl` 通过，并用新包真跑冒烟**（v0.29.0 曾误发自签包）。
- 应用内更新：digest、`codesign -R` Team HYAP444FN9（主包 + `vendor/bin`）、bundle id / 版本、`spctl` **任一不过就不替换**，失败回滚；不做断电保护（已拍板）。
- Agent24 凭证存 `~/.agentear/agent24/token`（0600），**不放钥匙串**（无 Team ID 时每次升级都弹密码）；不读也不删旧钥匙串项。
- 不要把 jason 的声音打进公开发布包（`assets/talk-voices/` 只放自举生成的参考）；声纹数据只留本机。
- 测试不许出声、不许联网、不许用麦克风（需要的标 `#[ignore]`）。不要设 `CARGO_TARGET_DIR`。
- 脚本一律不许裸调 `python3`（非交互环境会落到 Xcode 的 3.9.6）；边车钉 `$VENV/bin/python`。
- 改 `scripts/*.sh` 后跑 lint：bash 3.2 下 `$VAR` 紧跟全角字符会被当成变量名的一部分 → 一律写 `${VAR}`。
- **凡是源码里引用的文件，必须在仓库内**（`vendor/` 被 gitignore；`tests/script_defaults.rs` 钉着）。

**职责边界（ADR-0008）**：AgentEar 只做「听见」和「说出」。命令执行、确认 UI、回执、凭据管理归宿主 Agent24。
不要再加初始化向导 / 凭据管理 / 回执界面 / 历史列表。嵌入形态是 A3 附着式模块（`docs/agent24-embedding.md`，契约在 `contracts/`，改 schema 必须同步 fixtures）。

**选型（以 `docs/decisions/` 的 ADR 为准）**
- ASR 默认 `SenseVoiceSmall q8` + FSMN-VAD（`llama-funasr-sensevoice`，冷启动 0.2 s，逐次子进程）；泰语走 whisper.cpp（ADR-0004）；
  Qwen3-ASR 是可选高资源后端（ADR-0010，详见 knowledge.md「Qwen3-ASR 可选后端」）。
- 理解层 LLM：`Ornith-1.0-9B` MLX 6bit（ADR-0002），默认关。对话 LLM：默认本机 MiniCPM5-2B-4bit（8794）；已连接 Agent24 且宿主授予助手能力时，双击对话改走 Agent24 助手（会出本机），回复仍由 AgentEar 念出。TTS：VoxCPM2-4bit（8796），播报默认 MeloTTS。
- Rust 守护进程自身不内嵌 Python；外部推理服务是独立进程 + 明确协议边界（边车）。
- **ASR 侧分档**：默认档 ≤2 GiB（随包 builtin）；高资源档 ≤4 GiB（只限用户显式启用、不随包、峰值实测入库）。分档不是取消约束。
- **TTS 默认档只能是 4bit**（`tests/script_defaults.rs` 钉住）；8bit 不是「音质档」，没测出质量差异。

**存储语义**：`raw/audio/`（ASR 之前的原始字节，**先落盘 fsync 再 ASR**，不可重建）→ `derived/transcripts/`（可重算）→
`routes/`（下游决策，可重算）→ `kb/`（可从 `routes/` 全量重放 `--replay-kb`）。原始音频的持久化不得依赖任何下游步骤成功。
任务 / 日程这类带用户事后改动的状态属于 L3，**不能放进可重放的 `kb/` Markdown**（重放会覆盖用户改过的状态）。
崩溃留下的 `raw/.tmp` 要**抢救不要删**；抢救出的转写不上屏、不进剪贴板、不入知识库、不出声；正在录的文件靠 `flock` 识别，别的进程不许动。
文件导入（路径 A）零丢失；实时流（路径 B）有界丢失；热键录音每 5 s checkpoint，崩溃最多丢约 5 s。
**下游路由只消费 committed 的转写，不消费 provisional 的。**

**两种模式**：单击右 Command = 输入法模式（默认，不出声）；双击 = 对话模式（再加 LLM → TTS → 播放，按录音键打断）。
双击窗口 500 ms 对齐系统默认，不要凭手感调小。不要把模式做成只能改配置文件的开关。

**双工**：V1 = 推键式打断的半双工，是长期终态，不做 VAD 自动打断 / 双讲。不许写「体感接近全双工」。
不做全双工的理由是「没有已验证覆盖中泰且实时的本地候选」，不是「2 GB 预算做不到」；PersonaPlex 没测过，不许写「不存在方案」。

**边车**：连接优先、拉起兜底；拉起命令默认空（不写死开发机路径）；就绪等待必须异步；**只收自己拉起的进程**，
退出（菜单 + 信号两条路）都要收掉。孤儿按 pid 文件找，**先核对命令行再收或接回**（防 PID 复用误杀）；绝不按进程名杀。

**失败方向**：任何退路分支都必须有输出——宁可音色挑错、按原文念、原文上屏，也不能「有文字没声音、日志正常」。
配置迁移的判据是「新键根本没出现过」，不是「新键等于默认值」；新配置项缺键时老用户行为不变。

**语音指令与向外动作（不可松动）**
- 动作只有三种：`builtin` / `open_url`（只认 http / https / mailto，拒 `file:`）/ `http_post`。**绝不执行 shell。**
- 向外动作（http_post、mailto）必须二次确认：**先判否定再判肯定**；念给用户的和实际发出的是同一份 `pending.text`。
- 回执必须是真的：看退出码，curl 用 `--fail-with-body`，没写进去不许报「已发送」。
- 声纹口令的定位是防混淆，**不是安全 / 鉴权**（克隆声音能过），对外不许写成安全功能。

**隐私与 ASR 底线**
- `talk_llm_url` 等端点指向远端时，转写原文会出本机；默认必须是 127.0.0.1。
- SenseVoice 的 `--keep-tags` 必须开着（靠 `<|zh|>`/`<|en|>` 区分转写与日志）；不许退回「按有没有汉字判断」，否则非中文整段被丢。
- 所有 speech（Qwen3）进程跑在禁出站 TCP 的 `sandbox-exec` 里（只禁 TCP 不禁 UDP）；不要把 `speech` CLI 加回 Qwen3 转写路径。

**容易写错的结论（「M3 这轮的诚实边界」，全文见 knowledge.md）**
1. 天气回答是本地写死的场景，不是天气接口。
2. 泰语：MiniCPM5-2B 只声明 en/zh，泰语不稳定（夹英文、原样退回）。
3. 4bit 与 bf16 的质量对比没做；`benchmarks-talk.md`（MLX 4bit）与 `benchmarks-m3.md`（speech-swift bf16）不能互相引用。
4. 方言正不正宗只能人耳验收；方言的决定权在正文用词，instruct 只写方言名。
5. sandbox 里测出的 whisper / Metal 时延无效，要在正常 Terminal 复测。
6. 单次测量不是结论；只报中位数与极值。

## 去哪里查（knowledge.md 里的节名）

| 要改的东西 | 先读 |
|---|---|
| Qwen3-ASR 下载 / 沙箱 / 内存泄漏 / 运行时补丁 | 「Qwen3-ASR 可选后端」 |
| 模式切换、会话状态机、翻译输入、语音指令表、二次确认、回执 | 「M3 实时对话」下的各条 |
| 句子级流水线、切句、思考段过滤 | 「句子级流水线（v0.10.0）」 |
| 音色、方言、9B 方言改写边车、清亮女声 | 「音色与方言的用法」 |
| 参考音频采样率（「机器人声」）、refcache | 「音色「像机器人」的真凶」 + ADR-0009 |
| MLX 缓存上限、`/health` 的 mlx 块 | 「边车内存：上限与缓存回收」 |
| MLX stream 线程局部（SIGABRT） | 搜「MLX 的一个硬约束」 |
| 播报 TTS（MeloTTS） | 「播报 TTS」 |
| 输入法分段耗时 `--timings` | 「输入法模式的分段耗时与系统快照」 |
| 本机 Python 解释器选择 | 「这台机器上的 Python」 |
| M0 实测硬约束（token 过滤、`--keep-tags`、泰语、长音频分段） | 「M0 实测产出的硬约束」 |
| 知识库 / FTS5 中文分词 / 理解层 | 「M2 = 术语纠错 …」 |
| macOS 按键三个坑、TCC | 搜「按键相关的三个坑」 |

文档阅读顺序：`docs/milestones.md` → `docs/decisions/` → `docs/benchmarks.md` → `docs/ingest-design.md`。`docs/asr-selection.md` 已被 ADR-0001 推翻。
任务与进度：`docs/agent/tasks.md`、`docs/agent/progress.md`、跟进项 `docs/agent/followups.md`。

## 构建与测试

```bash
cargo build --release
cargo test                                         # 全量单测（7 条 ignored：要边车 / 联网 / 出声 / 真 whisper）
python3 -m unittest discover -s services/tts -p 'test_*.py'   # TTS 边车（要 numpy，响度那 3 条 skip 不算通过）
./target/release/agentear                          # 守护进程，Ctrl+Shift+R 开始/停止录音
./target/release/agentear --transcribe x.wav       # 离线转写（--lang 只认 th / auto）
./target/release/agentear --diagnose               # 环境自检
./target/release/agentear --say "你好"              # 只测 TTS（会出声）
./target/release/agentear --ask "…" [--no-stream]  # 文字 → LLM → TTS
./target/release/agentear --talk-turn q.wav --lang zh   # 完整一轮，走守护进程同一条路径
./target/release/agentear --match-command "…" --json    # 给宿主的提案契约（只提出，不执行）
./target/release/agentear --timings                # 分段耗时统计
scripts/bundle.sh                                  # 打 .app → dist/（需要 vendor/ 实体拷贝）
scripts/setup-talk.sh / serve-talk-llm.sh / serve-tts.sh   # 通话边车，不随包分发
```

其余子命令（`--fetch-thai`、`--fetch-qwen3`、`--asr-bench`、`--fetch-melo`、`--commands` …）见 knowledge.md「构建与测试」。
数据在 `~/.agentear/`（`AGENTEAR_DATA` 可覆盖）；ASR 二进制与模型在 `vendor/`（不入库）。日志写 stderr 和 `~/.agentear/agentear.log`。
CI 用 macOS runner，clippy 刻意不加 `-D warnings`。`external-links.yml` 每周检查模型下载 URL 是否还在，push 触发不了它。
