"""TTS backends for the local sidecar. Standard library only, except VoxCPM2.

Two backends, selectable with ``--backend``:

``say``
    macOS ``say`` + ``afconvert``. Zero downloads, zero Python packages,
    three languages (Tingting / Samantha / Kanya). This is the zero-dependency
    fallback required by ADR-0007 §4.2.

``voxcpm2`` (default)
    ``mlx-community/VoxCPM2-4bit`` through ``mlx-audio``. Apache-2.0 weights,
    48 kHz output, and the only local candidate measured to speak Thai
    (``docs/benchmarks-m3.md`` §6). Requires a Python 3.11+ virtualenv with
    ``mlx-audio`` installed — see ``scripts/setup-talk.sh``.

Both satisfy the same contract: ``synthesize(text, lang) -> bytes`` returning a
complete 16-bit PCM WAV. The sample rate is the backend's own (22050 for ``say``,
48000 for VoxCPM2) — the contract never pinned a rate, and callers must read it
from the WAV header.
"""

import io
import json
import queue
import struct
import subprocess
import tempfile
import threading
import time
import wave
from concurrent.futures import Future
from concurrent.futures import TimeoutError as FuturesTimeout
from pathlib import Path

SUPPORTED_LANGS = ("zh", "en", "th")

# macOS voices for the `say` backend. Not an inventory of installed voices:
# these three names must exist on the machine or `say` fails loudly.
VOICES = {"zh": "Tingting", "en": "Samantha", "th": "Kanya"}

MAX_WAV_BYTES = 16 * 1024 * 1024

#: The 4-bit MLX build of VoxCPM2. A local directory path is accepted too, which
#: is what makes the model replaceable without touching this file.
DEFAULT_VOXCPM2_MODEL = "mlx-community/VoxCPM2-4bit"


class TTSError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


#: 归一化目标：约 -20 dBFS 的 RMS。人耳对「一句话比另一句响 4 倍」极其敏感，
#: 而 VoxCPM2 不同次生成的 RMS 实测能差 **4.54 倍**（`scripts/measure-f0.py`）。
#: -20 dBFS ≈ 0.1 的 RMS：够响、又给峰值留了 6dB 以上余量。
TARGET_RMS = 0.1
#: 归一化后的峰值上限。**必须留**：只按 RMS 拉满会把峰值推过 1.0 削波成破音，
#: 而破音比「忽大忽小」更难听。
PEAK_CEILING = 0.97


def normalize_loudness(samples):
    """把一段音频的**响度**拉到统一水平，峰值不越界。

    这是「声量飘忽」的直接解法：VoxCPM2 每次生成的整体音量本来就随机，
    实测 RMS 差 4.54 倍。钉参考音频能把它压到 1.04 倍，但那是**副作用**不是保证——
    换个音色、换个语言就不一定了，所以这里再兜一层确定性的归一。

    ⚠️ **按整句归一，不按帧**（不做压缩器）：帧级压缩会改变韵律，
    而这段音频是要拿来做对话回答的，韵律比「音量绝对平」更重要。
    """
    try:
        import numpy as np
    except ImportError:
        return samples  # 裸 Python 环境（say 后端）用不到这个
    array = np.asarray(samples, dtype=np.float32).reshape(-1)
    if array.size == 0:
        return samples
    rms = float(np.sqrt(np.mean(array.astype(np.float64) ** 2)))
    if rms <= 1e-6:
        return samples  # 全静音，别去放大噪声
    gain = TARGET_RMS / rms
    peak = float(np.max(np.abs(array)))
    if peak * gain > PEAK_CEILING:
        gain = PEAK_CEILING / max(peak, 1e-9)
    return array * gain


def wav_from_float(samples, sample_rate):
    """Pack float samples in [-1, 1] into a mono 16-bit PCM WAV byte string.

    Peaks above 1.0 are clipped rather than wrapped: wrapping turns a loud
    sentence into noise, clipping only costs a little distortion.

    numpy is used when present — it is what converts an ``mx.array`` without a
    round trip through Python floats. The struct fallback keeps this module
    usable on a bare system Python, which is how the ``say`` backend runs.
    """
    try:
        import numpy as np
    except ImportError:
        values = samples.tolist() if hasattr(samples, "tolist") else list(samples)
        if not values:
            raise TTSError(500, "The TTS model produced no audio samples.")
        scaled = []
        for value in values:
            value = float(value)
            value = 1.0 if value > 1.0 else (-1.0 if value < -1.0 else value)
            scaled.append(int(value * 32767.0))
        pcm_bytes = struct.pack(f"<{len(scaled)}h", *scaled)
    else:
        array = np.asarray(samples, dtype=np.float32).reshape(-1)
        if array.size == 0:
            raise TTSError(500, "The TTS model produced no audio samples.")
        clipped = np.clip(array, -1.0, 1.0)
        pcm_bytes = (clipped * 32767.0).astype("<i2").tobytes()
    output = io.BytesIO()
    with wave.open(output, "wb") as audio:
        audio.setnchannels(1)
        audio.setsampwidth(2)
        audio.setframerate(int(sample_rate))
        audio.writeframes(pcm_bytes)
    return output.getvalue()


def join_audio(chunks):
    """Concatenate the waveform segments of one synthesis, in order."""
    if len(chunks) == 1:
        return chunks[0]
    try:
        import numpy as np
    except ImportError:
        joined = []
        for chunk in chunks:
            joined.extend(chunk.tolist() if hasattr(chunk, "tolist") else list(chunk))
        return joined
    return np.concatenate([np.asarray(chunk, dtype=np.float32).reshape(-1) for chunk in chunks])


class SayBackend:
    """macOS `say` + `afconvert`. The zero-dependency fallback."""
    name = "say"

    def __init__(self, timeout=30, voices=None):
        self.timeout = timeout
        self.voices_map = dict(voices or VOICES)
        self._slots = threading.BoundedSemaphore(5)
        self._lock = threading.Lock()
        self._children = set()
        self._stopping = False

    # -- interface ------------------------------------------------------
    def describe(self):
        return {"backend": self.name, "voices": dict(self.voices_map)}

    def available_langs(self):
        return {lang: voice for lang, voice in self.voices_map.items() if lang in SUPPORTED_LANGS}

    def synthesize(self, text, lang, voice=None, style=None, tone=None):
        """`voice` / `style` 对后端无意义（`say` 的音色由系统发音人决定）。

        **接住而不是拒绝**：HTTP 契约是共享的，调用方不该为了换后端而改请求体。
        但**不能静默**——用户点了「换音色」却发现没变化时，
        日志里得能看出「这个后端不支持」。
        """
        if voice or style or tone:
            log_once_unsupported_voice_style(voice, style, tone)
        voice = self.voices_map.get(lang)
        if voice is None:
            raise TTSError(400, "lang must be exactly one of: zh, en, th.")
        if not self._slots.acquire(blocking=False):
            raise TTSError(503, "TTS is busy with five requests; retry later.")
        try:
            deadline = time.monotonic() + self.timeout
            with tempfile.TemporaryDirectory(prefix="agentear-tts-") as directory:
                aiff = Path(directory) / "speech.aiff"
                wav = Path(directory) / "speech.wav"
                # stdin keeps text out of command-line arguments and treats '-' as text.
                self._run(
                    ["/usr/bin/say", "-v", voice, "-o", str(aiff), "-f", "-"],
                    deadline,
                    text.encode("utf-8"),
                )
                self._run(
                    ["/usr/bin/afconvert", str(aiff), str(wav), "-d", "LEI16", "-f", "WAVE"],
                    deadline,
                )
                return read_wav(wav)
        except OSError:
            raise TTSError(500, "Unable to run macOS audio tools or read their output.") from None
        finally:
            self._slots.release()

    # -- internals ------------------------------------------------------
    def _run(self, command, deadline, input_bytes=None):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TTSError(504, "Speech synthesis timed out.")
        # Register under the same lock used by close(), so shutdown misses no child.
        with self._lock:
            if self._stopping:
                raise TTSError(503, "TTS service is stopping.")
            child = subprocess.Popen(
                command,
                stdin=subprocess.PIPE if input_bytes is not None else subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            self._children.add(child)
        try:
            try:
                child.communicate(input=input_bytes, timeout=remaining)
            except subprocess.TimeoutExpired:
                child.kill()
                child.communicate()
                raise TTSError(504, "Speech synthesis timed out.") from None
            if self._stopping:
                raise TTSError(503, "TTS service is stopping.")
            if child.returncode != 0:
                tool = Path(command[0]).name
                raise TTSError(
                    500,
                    f"macOS {tool} failed (exit {child.returncode}); "
                    "check that the requested voice and audio tools are available.",
                )
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
            with self._lock:
                self._children.discard(child)

    def close(self):
        with self._lock:
            self._stopping = True
            for child in self._children:
                try:
                    child.kill()
                except ProcessLookupError:
                    pass
        # Each request's communicate() reaps its child before the server joins workers.


#: 语系/风格 → VoxCPM2 的 instruct 文案。
#:
#: ⚠️ **这是「创意描述」不是开关**：VoxCPM2 吃自然语言，效果没有硬保证。
#: `benchmarks-m3.md` §6.2.2 已经记过——方言到底生没生效，**当前没有客观判据**
#: （`language-id` 只到语言级，区分不了中文内部方言）。所以这里的每一条
#: 都只是「让模型朝那个方向走」，**必须在文档里写明未经人耳验收**。
#: 这几种是**方言**：文档要求控制指令只写方言名，且正文必须是方言本身。
#: `minnan`（闽南话）是官方列出的方言；`taiwan`（台湾腔）不是官方方言，当口音处理，
#: **不在这里**——它照常拼语气。正文改写成方言用词在 Rust 侧做（`src/dialect.rs`）。
DIALECT_STYLES = frozenset({"yue", "henan", "sichuan", "shandong", "dongbei", "tianjin", "minnan"})

#: 方言档固定用的音色（`assets/talk-voices/清亮女声.wav`），jason 2026-12-18 人耳验收。
#:
#: ⚠️ **方言档不能用普通话参考克隆**：用「女声」（普通话参考）克隆时，东北 / 粤 / 河南 / 天津 /
#: 闽南全被拉回普通话（实测，cfg 2/3/4 与 5 秒短参考都试过，只有四川话勉强）；
#: 不给参考时方言正宗，但官方文档明说「每次随机一个音色」，固定随机种子也拦不住（实测）。
#: 解法：先用音色设计（`年轻女性，声音自然清亮，东北话`）抽到一段 jason 认可的东北话女声，
#: 再拿它当**唯一**参考去克隆普通话和各方言——同一个人、方言不被压掉（7 种 × 2 遍人耳通过）。
#: 库里没有这条时退回用户选的音色（行为同以前），不报错。
DIALECT_VOICE = "清亮女声"

#: 方言档的 cfg_value（默认 2.0）。上面那轮验收用的就是 3.0：越大越听控制指令（方言名）。
DIALECT_CFG = 3.0

#: 其他档的 cfg_value——mlx_audio / 官方的默认值，不动。
DEFAULT_CFG = 2.0


def voice_and_cfg_for_style(style, entries, entry):
    """方言档 → 固定 `DIALECT_VOICE`（库里有才换）+ `DIALECT_CFG`；其余原样 + 默认 cfg。"""
    if style in DIALECT_STYLES:
        return entries.get(DIALECT_VOICE, entry), DIALECT_CFG
    return entry, DEFAULT_CFG


#: MLX 缓冲缓存的上限（256 MB）。
#:
#: **为什么是 256 MB**：合成一次 48 kHz 十几秒的音频，中间张量在几百 MB 量级；
#: 留 256 MB 够复用、又不会让池子无限长。设成 0 会让每次合成都要重新分配，
#: 反而更慢——**这是个折中，不是越小越好**。
CACHE_LIMIT_BYTES = 256 * 1024 * 1024

#: 上限**到底设上了没有**。`{"installed": bool, "api": str|None, "error": str|None}`。
#:
#: ⚠️ **MLX 没有 `get_cache_limit()`**（实测 mlx 0.32.2：`mx.get_cache_limit` 与
#: `mx.metal.get_cache_limit` 都不存在），所以「上限真的生效了吗」**读不回来**。
#: v0.17.0 的 `/health` 直接把想要的 256 当成事实报出去——那正是本仓库最忌讳的
#: **报喜不报忧**：调用失败时它照样报 256。现在改成**记录调用结果**。
#:
#: ⚠️ 而且这个失败是**会真的发生**的：`mx.metal.*` 在 0.32 已经废弃
#: （运行时会打 "will be removed in a future version. Use mx.set_cache_limit"），
#: 将来被删掉时，老写法会静默失效、池子重新变成无上限。所以**优先用新名字**，
#: 老名字只作为旧版本 mlx 的退路。
CACHE_LIMIT_STATE = {"installed": False, "api": None, "error": None}


def install_cache_limit():
    """给 MLX 缓冲池设上限。返回 `(api, error)`，并把结果记进 `CACHE_LIMIT_STATE`。

    两道闸里的第一道（第二道是每次合成后的 `clear_cache()`，见 `_release_mlx_cache`）。
    设不上**不影响合成**，但内存可能不回收——所以**必须留下痕迹**，不能静默。
    """
    CACHE_LIMIT_STATE.update({"installed": False, "api": None, "error": None})
    try:
        import mlx.core as mx
    except ImportError as error:
        CACHE_LIMIT_STATE["error"] = f"没有 mlx：{error}"
        return None, error

    # 顺序不能反：新名字在前，`mx.metal` 只是老 mlx 的退路。
    candidates = [("mx.set_cache_limit", getattr(mx, "set_cache_limit", None))]
    metal = getattr(mx, "metal", None)
    if metal is not None:
        candidates.append(("mx.metal.set_cache_limit", getattr(metal, "set_cache_limit", None)))

    errors = []
    for api, setter in candidates:
        if setter is None:
            errors.append(f"{api} 不存在")
            continue
        try:
            setter(CACHE_LIMIT_BYTES)
        except Exception as error:  # noqa: BLE001 - 调用失败不许影响合成
            errors.append(f"{api}: {error}")
            continue
        CACHE_LIMIT_STATE.update({"installed": True, "api": api})
        return api, None

    message = "；".join(errors) or "mlx 里没有任何 set_cache_limit"
    CACHE_LIMIT_STATE["error"] = message
    log_once(
        "MLX 缓存上限**没设上**（不影响合成，但内存可能不回收，池子会只增不减）: " + message
    )
    return None, RuntimeError(message)

STYLE_INSTRUCTS = {
    # ⚠️ **控制指令只写名字，不要写描述。**
    #
    # 官方 cookbook 的 "Keep Instructions Simple" 明说：
    #   In the Control Instruction, **simply type the dialect name**（例如 `Cantonese`）。
    #   **Adding too many complex voice instructions might spoil the broth.**
    #
    # 我们原来写的是「用四川话说，地道四川口音」——正是它警告的那类啰嗦描述。
    # 实测（jason 2026-09-15）：那么写出来的**根本不是四川话**；
    # 换成 `(四川话)` 之后才出四川腔。
    #
    # ⚠️ **但方言的决定性因素是正文**：usage guide 的 Dialect tips 写着
    #   「write the target text in that dialect's own vocabulary and expressions,
    #    not in standard Mandarin」——同一个 `(四川话)` 下，
    #   正文是地道四川话就出四川腔，正文是普通话就出普通话。
    #   所以这一栏只是**开关**，不能把普通话变成方言。
    "zh": "普通话",
    "yue": "广东话",
    "henan": "河南话",
    "sichuan": "四川话",
    "shandong": "山东话",
    "dongbei": "东北话",
    "tianjin": "天津话",
    "minnan": "闽南话",
    # 不是官方方言：当口音处理，照常拼语气（不在 DIALECT_STYLES 里）。
    "taiwan": "台湾腔",
    "en": "English",
    "en-gb": "British English",
    "en-us": "American English",
    "en-ca": "Canadian English",
    "th": "Thai",
}


#: 语气/情绪 → instruct。**默认 `warm`，这是实测挑出来的。**
#:
#: jason 2026-09-14 听完第一版说「像个机器人，一点感情都没有」。实测三个旋钮：
#:
#: | 配置 | 耗时 | F0 起伏 | 能量起伏 |
#: |---|---|---|---|
#: | 只写语种 | 3.90s | 3.53 半音 | 0.0736 |
#: | **加情绪描述** | 2.73s | **5.57** | **0.1196** |
#: | 情绪 + steps=5 | 1.46s | 4.10 | 0.0630 |
#: | 情绪 + steps=20 | 5.54s | 4.50 | 0.1012 |
#:
#: 结论：**加情绪描述是免费且显著的**（起伏 +58%/+62%），
#: 而 `inference_timesteps` 降到 5 只快 1.9 倍、**明显变平** → 不降档。
TONE_INSTRUCTS = {
    "warm": "亲切自然，像跟朋友聊天，语气有起伏，带一点微笑",
    "calm": "平静温和，语速平稳",
    "lively": "活泼明快，语调起伏明显",
    "serious": "沉稳专业，播报口吻",
    "crisp": "干练利落，简洁明快",
}


class VoiceLibrary:
    """音色库：一个目录里成对的 `<name>.wav` + `<name>.json`。

    `.json` 里存 `ref_text`（**必须**：克隆模式要参考音频对应的文本，
    文本不对会带偏）以及造它时的客观量（F0/RMS），便于事后判断哪条更稳。

    没有参考音频时**退化为不钉音色**（就是用户抱怨的那种飘忽），
    所以 `default` 为空时要明确告警，不要静默。
    """

    def __init__(self, directory, default=None):
        self.dir = Path(directory) if directory else None
        self.entries = {}
        self.load_error = None
        if self.dir and self.dir.is_dir():
            for wav in sorted(self.dir.glob("*.wav")):
                meta_path = wav.with_suffix(".json")
                meta = {}
                if meta_path.exists():
                    try:
                        meta = json.loads(meta_path.read_text())
                    except (OSError, ValueError) as error:
                        meta["ref_text_error"] = str(error)
                self.entries[wav.stem] = {
                    "name": wav.stem,
                    "wav": wav,
                    "ref_text": meta.get("ref_text"),
                    "f0_median": meta.get("f0_median"),
                    "rms": meta.get("rms"),
                }
        self.default = default or (next(iter(self.entries), None))

    def describe(self):
        return {
            name: {
                "ref_audio": str(e["wav"]),
                "ref_text": e["ref_text"],
                "f0_median": e["f0_median"],
                "rms": e["rms"],
            }
            for name, e in self.entries.items()
        }

    def get(self, name):
        if not self.entries:
            return None
        key = name if name in self.entries else self.default
        return self.entries.get(key)


_WARNED_NO_VOICE = threading.Event()
_WARNED_UNSUPPORTED = threading.Event()


def log_once_unsupported_voice_style(voice, style, tone=None):
    """`say` 后端不支持选音色/语系——喊一次，别让用户以为点了没生效。"""
    if not _WARNED_UNSUPPORTED.is_set():
        _WARNED_UNSUPPORTED.set()
        import sys

        print(
            f"⚠️ say 后端不支持 voice/style/tone（收到 voice={voice!r} style={style!r} tone={tone!r}）——"
            "那两个参数只有 voxcpm2 后端有效。",
            file=sys.stderr,
        )


_WARNED_NO_VOICE = threading.Event()


def log_once_no_voice():
    """没有参考音频时喊一次。**只喊一次**：这是每次合成都成立的事实，
    刷屏只会把真正重要的日志挤掉。"""
    if not _WARNED_NO_VOICE.is_set():
        _WARNED_NO_VOICE.set()
        import sys

        print(
            "⚠️ 音色库里没有参考音频 → 每次生成会随机换一个说话人"
            "（实测 F0 极差 65%、音量差 4.5 倍）。"
            "跑 services/tts/make_voice.py 造一个，或用 --voices-dir 指定目录。",
            file=sys.stderr,
        )


class VoxCpm2Backend:
    """``mlx-community/VoxCPM2-4bit`` held resident in this process.

    VoxCPM2 is tokenizer-free: it infers the language from the text, and there
    is no per-language voice to select. ``lang`` is still validated and still
    required — the service refuses to guess, because guessing wrong means the
    caller hears a language they cannot understand and cannot tell why.

    ## One dedicated MLX thread, and why it is not optional

    **MLX streams are thread-local.** Loading the weights on one thread and
    synthesizing on an HTTP worker thread does not raise a Python exception —
    it aborts the whole process:

        libc++abi: terminating due to uncaught exception of type std::runtime_error:
        There is no Stream(cpu, 1) in current thread.

    Measured 2026-09-14: the abort happens on the first request, after the
    model has generated, at the point where the lazy ``mx.array`` is finally
    evaluated (``np.asarray``). Touching only ``.shape``/``.size`` does **not**
    evaluate, which is exactly how a probe can "pass" and still leave this bug
    in place — the earlier probe did.

    So everything MLX touches — load, generate, joining segments, converting to
    numpy, packing the WAV — runs on one thread owned by this object, and HTTP
    workers hand work to it through a queue. That also happens to serialize
    synthesis, which is what we want anyway.

    One synthesis at a time. The previous five-way concurrency existed only
    because ``say`` spawns a process per request. ``MAX_TOKENS`` keeps a runaway
    generation bounded; the measured cost is ~2.4-4.2 s per short sentence on an
    M1 Max.
    """

    name = "voxcpm2"

    #: Guard rail: VoxCPM2 generates ~24 tokens per second of audio.
    MAX_TOKENS = 2000

    def __init__(self, model=DEFAULT_VOXCPM2_MODEL, timeout=60, queue_wait=0.0,
                 load_timeout=600, voices_dir=None, default_voice=None,
                 default_style=None, default_tone=None):
        self.model_id = str(model)
        # 音色库：**默认必须有一个**，否则就是用户抱怨的「每次换一个人」
        self.voices = VoiceLibrary(voices_dir, default_voice)
        self.default_style = default_style or "zh"
        self.default_tone = default_tone or "warm"
        self._ref_cache = {}
        self.timeout = timeout
        self.queue_wait = queue_wait
        self.sample_rate = 48000
        self.load_seconds = 0.0
        self._lock = threading.Lock()
        self._stopping = False
        self._jobs = queue.Queue()
        self._startup = Future()
        self._thread = threading.Thread(
            target=self._mlx_thread, name="voxcpm2-mlx", daemon=True
        )
        self._thread.start()
        try:
            self._startup.result(timeout=load_timeout)
        except FuturesTimeout:
            raise TTSError(500, "VoxCPM2 model load timed out.") from None
        except TTSError:
            raise
        except Exception as error:  # noqa: BLE001 - startup failure is actionable
            raise TTSError(500, f"VoxCPM2 model failed to load: {error}") from None

    # -- interface ------------------------------------------------------
    def describe(self):
        return {
            "backend": self.name,
            "model": self.model_id,
            "sample_rate": self.sample_rate,
            "load_seconds": round(self.load_seconds, 3),
            # **峰值 RSS 自报**：仓库规矩是「高资源档的峰值 RSS 必须实测入库」，
            # 而在 macOS 沙箱里 `ps`/`top` 都读不到别人的内存——
            # 让进程自己报才是最可靠的口径（ru_maxrss 在 macOS 上是字节）。
            "peak_rss_mb": self.peak_rss_mb(),
            "default_voice": self.voices.default,
            "default_style": self.default_style,
            "default_tone": self.default_tone,
            "tones": sorted(TONE_INSTRUCTS),
            "voices": sorted(self.voices.entries),
            "styles": sorted(STYLE_INSTRUCTS),
            "loudness": {"target_rms": TARGET_RMS, "peak_ceiling": PEAK_CEILING},
            # ⚠️ **MLX 自己报的内存**（v0.18.0 补进 /health）。
            #
            # 为什么非要有它：`peak_rss_mb` 是 `ru_maxrss`（历史峰值，只增不减），
            # 而 `ps` 的 RSS 会被 macOS 回收/压缩 —— **两个都看不出"现在是不是在涨"**。
            # MLX 的 active/cache 才是它真正持有的量：
            #   cache 应该被 CACHE_LIMIT_BYTES(256MB) 压着；active 应当稳定。
            # 这次内存暴涨排查时就是因为没有这组数，只能靠猜。
            "mlx": self._mlx_memory(),
        }

    def _mlx_memory(self):
        """`{"active_mb":…, "cache_mb":…, "peak_mb":…, "cache_limit_*":…}`；没 mlx 时 None。

        `active/cache/peak` 是 MLX 自己报的**事实**；`cache_limit_*` 是**意图 + 调用结果**
        （MLX 不给读回上限，见 `CACHE_LIMIT_STATE` 的注释）。
        """
        try:
            import mlx.core as mx

            return {
                "active_mb": mx.get_active_memory() // (1024 * 1024),
                "cache_mb": mx.get_cache_memory() // (1024 * 1024),
                "peak_mb": mx.get_peak_memory() // (1024 * 1024),
                # ⚠️ 这是**我们想要的值**，不是读回来的——MLX 没有
                # `get_cache_limit()`（实测 0.32.2 两个命名空间都没有）。
                # 「设上了没有」看下面两项，别把这个数当成事实。
                "cache_limit_mb": CACHE_LIMIT_BYTES // (1024 * 1024),
                "cache_limit_set": CACHE_LIMIT_STATE["installed"],
                "cache_limit_api": CACHE_LIMIT_STATE["api"],
                "cache_limit_error": CACHE_LIMIT_STATE["error"],
            }
        except Exception:  # noqa: BLE001 - 读数拿不到不是错误
            return None

    def peak_rss_mb(self):
        """本进程峰值 RSS（MB）。macOS 上 `ru_maxrss` 单位是**字节**。"""
        import resource

        return round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (1024 * 1024))

    def available_langs(self):
        # Language is inferred from the text; no separate voice per language.
        return {lang: self.model_id for lang in SUPPORTED_LANGS}

    def synthesize(self, text, lang, voice=None, style=None, tone=None):
        if lang not in SUPPORTED_LANGS:
            raise TTSError(400, "lang must be exactly one of: zh, en, th.")
        style = style or self.default_style
        if style not in STYLE_INSTRUCTS:
            raise TTSError(400, f"unknown style {style!r}; known: {sorted(STYLE_INSTRUCTS)}")
        # 方言档反正换成 DIALECT_VOICE：配置里的音色已改名 / 删掉也不该让方言 400。
        dialect_override = style in DIALECT_STYLES and DIALECT_VOICE in self.voices.entries
        entry = self.voices.get(None if dialect_override else voice)
        if not dialect_override:
            if self.voices.entries and entry is None:
                raise TTSError(400, f"unknown voice {voice!r}; known: {sorted(self.voices.entries)}")
            if voice and voice not in self.voices.entries:
                raise TTSError(400, f"unknown voice {voice!r}; known: {sorted(self.voices.entries)}")
        tone = tone or self.default_tone
        if tone not in TONE_INSTRUCTS:
            raise TTSError(400, f"unknown tone {tone!r}; known: {sorted(TONE_INSTRUCTS)}")
        # The lock is what turns "second request arrives mid-synthesis" into an
        # explicit 503 instead of an unbounded queue.
        if not self._lock.acquire(timeout=self.queue_wait):
            raise TTSError(503, "TTS is busy synthesizing; retry later.")
        try:
            if self._stopping:
                raise TTSError(503, "TTS service is stopping.")
            job = Future()
            self._jobs.put((text, style, tone, entry, job))
            try:
                return job.result(timeout=self.timeout)
            except FuturesTimeout:
                # The MLX thread cannot be interrupted mid-generation, so the
                # work keeps running; the caller is told rather than left hanging.
                raise TTSError(504, "Speech synthesis timed out.") from None
        finally:
            self._lock.release()

    def close(self):
        self._stopping = True
        self._jobs.put(None)

    # -- the MLX thread -------------------------------------------------
    def _mlx_thread(self):
        try:
            import mlx.core as mx

            # Own a stream on this thread before anything else touches MLX.
            mx.set_default_stream(mx.new_stream(mx.default_device()))
            # ⚠️ **给 MLX 的缓冲缓存设上限**（2026-09-15 加，jason 报了一次内存暴涨）。
            #
            # MLX 释放张量时**不把 Metal 缓冲还给系统**，而是留在自己的缓存池里；
            # 默认上限很宽松，于是一个长期跑着的服务在反复合成之后
            # **RSS 只增不减**。实测过一次「跑了快一小时、涨到几十 GB」的报告
            # （我没能复现出那个数字，但短文本循环确实稳定在 ~200 MB，
            #   说明增长来自重负荷路径：98 秒长参考 + 长文本）。
            #
            # 两道闸：① 缓存上限（超了 MLX 自己回收）；② 每次合成后主动 clear_cache。
            install_cache_limit()

            from mlx_audio.tts.utils import load_model

            started = time.monotonic()
            self._model = load_model(self.model_id)
            self.load_seconds = time.monotonic() - started
            self.sample_rate = int(getattr(self._model, "sample_rate", 48000))
            # **同步做，不是"起来之后再说"**：`_warm_ref_caches` 内部把每一步都
            # 包在自己的 try/except 里，不会让这个构造函数失败；放在
            # `set_result` 之前是为了让"边车就绪"真正意味着"缓存已经热了"——
            # 否则调用方以为边车已经可以快速响应，第一批请求却还要跟催热
            # 抢同一条 MLX 线程。
            self._warm_ref_caches()
            self._startup.set_result(True)
        except BaseException as error:  # noqa: BLE001 - surfaced to __init__
            self._startup.set_exception(error)
            return
        while True:
            job = self._jobs.get()
            if job is None:
                return
            text, style, tone, entry, future = job
            try:
                audio, sample_rate = self._generate(text, style, tone, entry)
                future.set_result(
                    wav_from_float(normalize_loudness(audio), sample_rate or self.sample_rate)
                )
            except BaseException as error:  # noqa: BLE001 - surfaced to the caller
                future.set_exception(error)

    def _warm_ref_caches(self):
        """Build a `refcache.RefCache` for every known voice, once, at startup.

        Runs on the MLX thread (same constraint as everything else in this
        class — MLX streams are thread-local). **All voices in the library**
        get warmed unconditionally, not just the configured default: there
        are only two today (男声/女声, see `assets/talk-voices/`), warming
        both means switching the default via the tray menu stays fast without
        this class needing to know anything about menu state. If more voices
        are added later, warming grows with them — no code change needed.

        This is pure optimization. Any failure here (missing model internals
        on an unexpected `mlx_audio` version, a malformed reference file, the
        test suite's stub model that only implements `.generate()`) is caught
        and logged, never raised — `_generate` falls back to the unmodified
        `self._model.generate()` path for any voice that isn't in the cache,
        exactly as if this method had never run.

        ⚠️ **No staleness check.** This reads each voice's `.wav`/`.json` once,
        here, at startup. If a voice's reference file is replaced on disk
        while this process is still running, the cache keeps serving the old
        reference until the sidecar restarts. Acceptable under the current
        assumption that voices are static assets (`assets/talk-voices/`, only
        changed by shipping a new build or by `make_voice.py` before the
        sidecar is (re)started) — revisit if that assumption stops holding
        (e.g. a future "record your own voice" feature that writes into
        `voices_dir` while the sidecar is live).
        """
        if not self.voices.entries:
            return
        import sys

        try:
            import refcache
        except Exception as error:  # noqa: BLE001 - optimization, not a requirement
            print(f"⚠️ 参考音色缓存不可用（{error!r}），每次合成都会重新处理参考音色", file=sys.stderr)
            return
        try:
            refcache.patch_multi_token_cache_continuation(self._model)
        except Exception as error:  # noqa: BLE001 - see docstring
            print(f"⚠️ 参考音色缓存补丁没打上（{error!r}），每次合成都会重新处理参考音色", file=sys.stderr)
            return
        for name, entry in self.voices.entries.items():
            started = time.monotonic()
            try:
                # 不传 ref_text——参考音色克隆这条路径（Mode 3）根本不读它，
                # 见 refcache.build_ref_cache 的 docstring。
                self._ref_cache[name] = refcache.build_ref_cache(self._model, str(entry["wav"]))
            except Exception as error:  # noqa: BLE001 - this voice falls back, others still try
                print(f"⚠️ 音色 {name!r} 的参考缓存建立失败（{error!r}），这个音色每次都会重新处理参考音色", file=sys.stderr)
                continue
            print(f"音色 {name!r} 的参考缓存已建立（{time.monotonic() - started:.2f}s）", file=sys.stderr)

    def _load_ref(self, entry):
        """把参考音频交给模型——**给路径，不给数组**。

        ⚠️ **这里踩过一个很隐蔽的坑（2026-09-15 定位）**：原来用
        `mlx_audio.utils.load_audio(path)` 预解码成数组缓存起来，看着是优化，
        实际是错的 ——

        - `load_audio(path)` 的默认目标是 **24 kHz**，它会把 48 kHz 的参考
          重采样到 24 kHz 再返回；
        - 返回的是**裸 mx.array，不带采样率**；
        - 而模型的 `_encode_wav` 拿到数组时**只能按它自己假定的速率解释**，
          拿到**路径**时才会自己正确解码 + 重采样。

        后果：参考音频被按错误速率解释 → **克隆出来的音高整体偏了一个八度**。
        实测同一条 48 kHz 参考（F0 142.4 Hz）：

            给路径（正确）→ 输出 147.7 / 133.7 / 150.5 Hz  ✅ 跟住
            给数组（原做法）→ 输出 287.4 Hz                ❌ 高了一倍

        这就是「换成谁的参考都是同一个机器人声」的真正原因 ——
        跟参考音频的质量、跟 instruct、跟量化档都无关。

        ⚠️ **这条 docstring 曾经写错过一句话，2026-09-19 更正**：「代价是每次合成
        重读一次参考 wav，相对合成时长可以忽略」——把成本理解成了**文件 I/O**，
        实际成本是**计算**：每次都要把参考文本重新过一遍 `base_lm` 的初始前向，
        实测 **~2.8s**，是短句合成里最大的单项开销，不是可忽略的量级
        （`docs/decisions/0009-tts-chunked-streaming.md` §3.3）。真正省掉这笔
        重复计算的是 `refcache.py`（`_warm_ref_caches`/`_ref_cache`），不是这里——
        这个方法本身现在只在**没有可用缓存**时才会被真正用到（见 `_generate`）。
        """
        if entry is None:
            return None, None
        return str(entry["wav"]), entry.get("ref_text")

    def _generate(self, text, style, tone, entry):
        """Pick the reference-cached fast path if one exists for this voice,
        otherwise fall back to the uncached path (`_generate_uncached`).

        The instruct string is computed once here and shared by both paths —
        it's identical either way, only how the reference gets processed
        differs (see `refcache.py`'s module docstring for why).
        """
        # ⚠️ **方言档只给方言名，不拼语气描述。**
        #
        # 文档的 "Keep Instructions Simple" 警告：控制指令里加太多复杂描述
        # 「might spoil the broth」。而 jason 实测认可的那一版四川话（2026-09-15）
        # 用的正文前缀就只有 `(四川话)` 三个字、**没有**任何语气描述。
        #
        # 所以：方言（含粤语等）→ instruct = 方言名本身；
        # 其余语系（普通话/英/泰）→ 保留「语气，语系」的拼法（语气是实测调出来的）。
        if style in DIALECT_STYLES:
            instruct = STYLE_INSTRUCTS[style]
        else:
            instruct = f"{TONE_INSTRUCTS[tone]}，{STYLE_INSTRUCTS[style]}"
        # 方言档换成固定的方言音色 + 更高 cfg（见 `DIALECT_VOICE` 的注释）。
        library = getattr(self, "voices", None)
        entries = library.entries if library is not None else {}
        entry, cfg_value = voice_and_cfg_for_style(style, entries, entry)

        # `.get("name")` 不是 `entry["name"]`——虽然 VoiceLibrary 建的每个 entry
        # 都带 "name"，正常运行时不可能触发 KeyError，但防御性地不假设调用方
        # 未来传进来的一定是那个精确形状（比如经过 pickle/序列化的 entry）。
        voice_name = entry.get("name") if entry else None
        cached = self._ref_cache.get(voice_name) if voice_name else None
        if cached is not None:
            try:
                import refcache

                audio, sample_rate = refcache.generate_with_cache(
                    self._model, cached, text, instruct, self.MAX_TOKENS,
                    cfg_value=cfg_value,
                )
                _release_mlx_cache()
                return audio, sample_rate or self.sample_rate
            except TTSError:
                raise
            except Exception as error:  # noqa: BLE001 - 捕获到异常就退回老路（T3.4.8 的教训）
                # ⚠️ **把这个音色的缓存直接扔掉，不是只这一轮不用它。**
                # 失败原因大概率是确定性的（mask 补丁没打上、模型内部形状变了、
                # mlx_audio 升级后接口不兼容……），留着它只会让**以后每一次**
                # 这个音色的请求都先白跑一遍缓存路径、再退回慢路径——比直接
                # 从一开始就退回慢路径更差。一次失败就永久禁用，下次边车重启
                # 会重新尝试预热。
                self._ref_cache.pop(voice_name, None)
                _release_mlx_cache()
                log_once(
                    f"音色 {voice_name!r} 的参考缓存续接失败（{error!r}），"
                    "这个音色本轮起改用未缓存的合成路径（慢，但正确）；"
                    "**不覆盖原生调用卡死/挂起的情况**——那种失败走的是 "
                    "synthesize() 自己的 timeout，不经过这里"
                )
        return self._generate_uncached(text, instruct, entry, cfg_value)

    def _generate_uncached(self, text, instruct, entry, cfg_value=DEFAULT_CFG):
        """Collect every segment of the generator into one waveform.

        ``mlx_audio``'s ``generate`` is a **generator**, not a call returning one
        result: a long text can come back as several segments that have to be
        joined in order. Measured on an M1 Max, a short spoken sentence is
        emitted as a single segment — 2.4-4.2 s from call to full audio — so
        there is currently nothing to stream to the caller early.

        This is the path every request took before `refcache.py` (T3.4.13
        Phase 2) — still the only path for a voice whose cache failed to
        build, or wasn't warmed (e.g. added to the voices directory after
        this process started; see `_warm_ref_caches`).
        """
        chunks = []
        sample_rate = None
        # **钉音色**：给了参考音频就走克隆模式，不给才会每次随机换人。
        ref_audio, ref_text = self._load_ref(entry)
        if ref_audio is None:
            log_once_no_voice()
        try:
            for segment in self._model.generate(
                text=text,
                max_tokens=self.MAX_TOKENS,
                ref_audio=ref_audio,
                ref_text=ref_text,
                instruct=instruct,
                cfg_value=cfg_value,
            ):
                audio = getattr(segment, "audio", None)
                if audio is None:
                    continue
                chunks.append(audio)
                sample_rate = getattr(segment, "sample_rate", None) or sample_rate
        except TTSError:
            raise
        except Exception as error:  # noqa: BLE001 - reported as a 500 JSON body
            _release_mlx_cache()
            raise TTSError(500, f"VoxCPM2 synthesis failed: {error}") from None
        if not chunks:
            raise TTSError(500, "VoxCPM2 produced no audio segments.")
        # ⚠️ **合成完主动把 MLX 的缓冲缓存还给系统。**
        # 不做这一步时，池子里的空闲缓冲会一直留着 —— 服务跑得越久、占得越多。
        # 放在 `finally` 语义上不合适（出错时也要清），所以这里在返回前一并清掉，
        # 异常路径由下面的 except 分支再清一次。
        _release_mlx_cache()
        return join_audio(chunks), sample_rate


def log_once(message):
    """只喊一次的告警（避免每轮刷屏）。"""
    global _LOGGED_ONCE
    if message in _LOGGED_ONCE:
        return
    _LOGGED_ONCE.add(message)
    import sys as _sys

    print(f"⚠️ {message}", file=_sys.stderr)


_LOGGED_ONCE = set()


def _release_mlx_cache():
    """把 MLX 的 Metal 缓冲缓存还给系统。**失败不算错**（老版本没这个 API）。"""
    try:
        import mlx.core as mx

        mx.clear_cache()
    except Exception:  # noqa: BLE001 - 清理失败不该影响这一轮合成
        pass


def mlx_memory_mb():
    """MLX 自己报的内存（MB）。**这是查内存增长唯一靠谱的读数**：
    `ps` 看到的 RSS 会被系统回收/压缩，而这里的 active/cache 是 MLX 真实持有量。

    返回 `(active, cache, peak)`；老版本或没装 mlx 时返回 `None`。
    """
    try:
        import mlx.core as mx

        return (
            mx.get_active_memory() // (1024 * 1024),
            mx.get_cache_memory() // (1024 * 1024),
            mx.get_peak_memory() // (1024 * 1024),
        )
    except Exception:  # noqa: BLE001
        return None


def read_wav(path):
    data = Path(path).read_bytes()
    if len(data) > MAX_WAV_BYTES:
        raise TTSError(500, "Generated WAV exceeds the 16 MiB response limit.")
    validate_wav_bytes(data)
    return data


def validate_wav_bytes(data):
    """Reject empty or non-16-bit PCM before it reaches the caller."""
    if len(data) > MAX_WAV_BYTES:
        raise TTSError(500, "Generated WAV exceeds the 16 MiB response limit.")
    try:
        with wave.open(io.BytesIO(data), "rb") as audio:
            frames = audio.getnframes()
            frame_size = audio.getnchannels() * audio.getsampwidth()
            if audio.getsampwidth() != 2 or frames == 0:
                raise ValueError("Expected non-empty 16-bit PCM")
            if len(audio.readframes(frames)) != frames * frame_size:
                raise ValueError("Truncated audio")
    except (wave.Error, EOFError, ValueError):
        raise TTSError(500, "The TTS backend produced an empty or invalid 16-bit WAV.") from None
    return data


def build_backend(kind, model=None, timeout=None, queue_wait=0.0,
                  voices_dir=None, default_voice=None, default_style=None,
                  default_tone=None):
    if kind == "say":
        return SayBackend(timeout=timeout if timeout is not None else 30)
    if kind == "voxcpm2":
        return VoxCpm2Backend(
            model=model or DEFAULT_VOXCPM2_MODEL,
            timeout=timeout if timeout is not None else 60,
            queue_wait=queue_wait,
            voices_dir=voices_dir,
            default_voice=default_voice,
            default_style=default_style,
            default_tone=default_tone,
        )
    raise TTSError(500, f"unknown backend {kind!r}")


def describe_for_log(backend):
    return json.dumps(backend.describe(), ensure_ascii=False)
