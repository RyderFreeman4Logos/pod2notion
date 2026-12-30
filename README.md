# pod2notion

把一集节目的 HTTP(S) 链接交给 yt-dlp，使用 ElevenLabs Scribe 做原语言转录与说话人分离，保存原始 JSON、带时间戳的 Markdown，并可发布到 Notion。可选用本机的 hymt 中英互译，再用 md2audio 朗读译文。pod2notion 从 PATH 启动这些独立的 CLI 进程，Notion 同步也通过 `nln api` 或 `ntn api` 完成。

## 项目架构与设计边界

> 以下为当前版本的架构与设计边界（[#10](https://github.com/RyderFreeman4Logos/pod2notion/issues/10)、[#11](https://github.com/RyderFreeman4Logos/pod2notion/issues/11)、[#12](https://github.com/RyderFreeman4Logos/pod2notion/issues/12)、[#13](https://github.com/RyderFreeman4Logos/pod2notion/issues/13)、[#14](https://github.com/RyderFreeman4Logos/pod2notion/issues/14)、[#16](https://github.com/RyderFreeman4Logos/pod2notion/issues/16)）：下载、离线 URL 规范化与跨变体缓存复用、转录、无说话人标注的规范渲染与发布、不可变 ASR 指纹与派生段指纹分离、原生章节对齐的紧凑段落、以经过校验的 Markdown 作为翻译（`hymt`）与音频合成（`md2audio`）的阶段接口，以及仅按模式启动受控外部 CLI（不内置通用文本 LLM 编排）的职责边界均已实现。下方使用说明描述当前版本的实际行为。

pod2notion 是一个用 Rust 实现的、可断点续跑的媒体转录与转换工具。它遵循简单、可组合、可重放的设计原则，将专业任务委托给用户已经配置好的独立 CLI，不负责理解、评价或改写节目内容。

```mermaid
flowchart TD
    U["节目 URL"] --> D["yt-dlp / FFmpeg"]
    D --> A["ElevenLabs ASR"]
    A --> R["不可变 ASR JSON、请求记录与时间轴"]
    D -->|原生来源元数据| P["确定性 Rust 渲染与校验"]
    R --> P
    P --> M["原语言 Markdown"]
    M -->|可选发布| N["Notion"]
    M --> E["外部 Agent：阅读、分析、讨论"]
    N --> E
    M -->|可选翻译| H["hymt：已配置的翻译工具"]
    H --> T["译文 Markdown"]
    T -->|可选朗读| V["md2audio：已配置的 TTS 工具"]
    V --> O["音频文件"]
```

- **原始证据与文本接口分离**：保留不可变的 ASR JSON、词级时间戳及请求记录；原语言 Markdown 是供人和 Agent 阅读、发布及翻译的统一文本产物。Notion 发布同一逻辑文档，不单独改写内容。
- **Markdown 优先**：hymt 以已保存且通过校验的原语言 Markdown 为输入，必要时只提取正文并按确定性规则分块，保留原文定位与完整性信息，生成完整的译文 Markdown。md2audio 以译文 Markdown 为基础，确定性地提取需朗读的文本，避免朗读时间戳、段号、来源元数据与非语音事件。翻译与朗读均不需要先发布到 Notion，也不应分别从 ASR 重建另一份独立正文。
- **不推断说话人身份**：默认 Markdown 与 Notion 不标注说话人姓名、角色或匿名 ID；保留 ASR 原生 diarization 作为内部元数据，可用于段落边界和可选多音色朗读。不需要语义推断或姓名映射。
- **确定性与保真度**：保留全部转录正文、时间定位、段号覆盖和原生章节（若存在）。禁止自动纠错、摘要、润色、生成章节或其他语义加工；来源与派生版本应可验证，格式转换不能改变正文。
- **成本与职责边界**：正常流程不调用通用文本 LLM，不引入 LLM 凭据、提示词模板、Agent 运行时、自动纠错、摘要、说话人身份推断、语义章节生成或通用模型服务。翻译与 TTS 直接使用本机已配置的 hymt、md2audio CLI；本机调用 CLI 不等于其后端一定离线（例如 Edge TTS 会联网请求）；所请求的工具不可用或失败时显式报错退出，绝不静默回退到通用文本 LLM。未安装 hymt / md2audio 时，普通转录与 Notion 发布不受影响。外部 Agent 是产物的消费者，而不是生产流程的必需阶段。
- **独立重放与缓存**：各阶段保存产物及必要的校验信息，后续阶段从已完成的上游产物恢复；改变导出格式或重新发布不得隐式触发收费 ASR。优先复用现有检查点机制，不引入新的工作流引擎、数据库或多余的中间格式。

相关实现任务：[#10](https://github.com/RyderFreeman4Logos/pod2notion/issues/10)（取消公开说话人标注）、[#11](https://github.com/RyderFreeman4Logos/pod2notion/issues/11)（职责边界）、[#12](https://github.com/RyderFreeman4Logos/pod2notion/issues/12)（来源与保真度）、[#13](https://github.com/RyderFreeman4Logos/pod2notion/issues/13)（原生章节边界）、[#14](https://github.com/RyderFreeman4Logos/pod2notion/issues/14)（Markdown 阶段接口）、[#16](https://github.com/RyderFreeman4Logos/pod2notion/issues/16)（URL 规范化与离线 ASR 缓存复用）。

## 安装

Agent 可以按需读取[安装与配置技能](skills/install-pod2notion/SKILL.md)和[转录与重放技能](skills/transcript-translate/SKILL.md)。

Linux x86-64 和 ARM64 都可以用 mise 从 Git 安装。需要可用的 Git、Cargo、Rust 1.89 或更新版本，以及系统的 C 链接器。在启用 mise 的终端执行以下命令。首次安装会在本机编译。

```sh
mise use --global 'cargo:https://github.com/RyderFreeman4Logos/pod2notion@branch:main'
pod2notion --version
pod2notion doctor
```

这条全局配置跟随 `main` 分支。手动拉取最新提交并重新编译时执行以下命令。更新后可以用 `mise which pod2notion` 查看正在运行的二进制路径。

```sh
mise install --force 'cargo:https://github.com/RyderFreeman4Logos/pod2notion@branch:main'
```

同一个包版本号可以对应多个分支提交。要核对已安装版本，分别查看 Cargo 安装收据中的 Git 提交（`#` 后的哈希）和远端分支提交。

```sh
tool='cargo:https://github.com/RyderFreeman4Logos/pod2notion'
jq -r '.installs | keys[]' "$(mise where "$tool")/.crates2.json"
git ls-remote https://github.com/RyderFreeman4Logos/pod2notion refs/heads/main
```

本机使用的 `mise-auto-update` 服务会比较这两个提交。远端分支有变化时，它用 mise 在临时目录构建，核对新收据后替换已安装的版本。普通安装只需上面的 `mise use` 命令。

从源码安装可使用 Rust 1.89 或更新版本，在源码目录执行以下命令。

```sh
cargo install --path . --locked --root "$HOME/.local"
pod2notion doctor
```

源码安装后将 `~/.local/bin` 加入 PATH。转录需要 yt-dlp、FFmpeg、ffprobe 和支持 `speech-to-text convert` 的官方 ElevenLabs CLI。使用 `elevenlabs auth login` 或在运行环境中设置 `ELEVENLABS_API_KEY`。下载单个已结束的节目。可用 `POD2NOTION_YTDLP_CONFIG` 指定绝对路径，加载自己的 yt-dlp cookies、代理等下载配置。请使用专门的下载配置，保留 CLI 指定的文件名、单集选择和 JSON 输出。

默认使用批量模型 `scribe_v3`，自动识别语言，返回词级时间、说话人 ID 及音频事件。可以通过 `--language en`、`--model` 或重复的 `--keyterms TERM` 指定参数。Keyterms 会产生额外费用。说话人标签来自模型，不代表身份已经核实。[ElevenLabs 批量接口](https://elevenlabs.io/docs/api-reference/speech-to-text/convert)

需要调节识别时，可以指定 `--num-speakers 2` 或 `--diarization-threshold 0.22`，以及 `--seed` 和 `--temperature`。Scribe v3 还支持重复指定 `--secondary-language-code zh`（需同时给出主语言）和 `--numbers-format digits|words`。数字格式是呈现选项。命令参数和配置文件的 `[asr]` 示例适用于新版本，Telegram 也会读取此配置。已有节目需要显式 `--retranscribe` 才能更改该次请求的参数。

只有各频道确实独立录制不同说话人时使用 `--multi-channel 2`（支持 2–5 个声道）。会验证输入声道数，并保留重叠发言的时间。模型按实际声道分开收费，普通混音继续使用默认请求。用 `--asr-preview` 查看待提交时长和价格估算，查看新设置时可以同时加 `--retranscribe`。预览可能准备本地音频。 [ElevenLabs 多声道文档](https://elevenlabs.io/docs/eleven-api/guides/how-to/speech-to-text/batch/multichannel-transcription)

`--context-keyterms` 启用本地术语筛选。候选来自缓存的标题、简介、标签和章节。`--keyterm-glossary FILE` 可重复指定每行一个术语的 UTF-8 文件，只加入与节目内容匹配的条目。`--keyterm-limit` 默认是 20。手动指定的 `--keyterms TERM` 或配置中的 `keyterms` 优先。用 `--asr-preview` 查看实际列表和来源。术语会保存在 ASR 计划里，修改后要用 `--retranscribe` 创建新版本。有术语的请求按基础价格加 20%，超过 100 个术语时每次请求至少按 20 秒计费。已有记录可继续离线重放。 [ElevenLabs Keyterm prompting](https://elevenlabs.io/docs/api-reference/speech-to-text/convert)

## 转录、恢复与重放

```sh
pod2notion 'https://x.com/miriberkeley/status/2122788506519134377' -o ./output
pod2notion ingest 'https://example.org/episode' --no-notion
pod2notion ingest --audio-file interview.wav --no-notion
pod2notion ingest --audio-file interview.wav --asr-preview
pod2notion ingest --batch urls.txt -o ./output
```

Markdown 始终写入 `-o/--output-dir`，默认当前目录。进度和 episode ID 在 stderr。成功时 stdout 返回经过全文读回的 Notion URL，本地模式返回文件路径。同一个 URL 再次执行会从已保存的步骤继续。已验证的 ASR 直接复用，Notion 读回核对同一页。批处理每行一个 URL，顺序执行，遇错停止。旧脚本也可继续使用 `resume EPISODE_ID`。

```sh
episode=Twitter-2122788000832585728-5078b92febdb
pod2notion status "$episode"
pod2notion 'https://x.com/miriberkeley/status/2122788506519134377' -o ./output
pod2notion render "$episode" --stdout | hymt -l zh
pod2notion render "$episode" --granular -o ./output
pod2notion render "$episode" --format srt -o ./output
pod2notion render "$episode" --format vtt --stdout -o ./output
```

本地录音使用 `ingest --audio-file FILE`，无需公开链接。文件先按原字节导入缓存，同一份音频即使改名也复用已有节目和 ASR。默认保留原音频，`retain_audio = false` 可在处理后清理缓存副本。预览会准备缓存并显示待提交时长与费用估算。

### 保留原声特征的译配

预设语音不足时，CLI 和 Telegram 默认按原文发言字符总量排序。
`--random-reuse-policy ranked` 为前 N−1 位说话人保留独立音色，按排名分配首选音色，
其余说话人统一使用最后一个音色。发言量相同按首次出现顺序排序。
`threshold` 为排名前两位与达到发言比例阈值的
标签保留音色，始终留出至少一个供其他标签共享。可用
`--principal-speaker-min-share` 设置阈值，默认 0.10，在 ranked 模式下
不参与分配。CLI 配置放在 `[casting]`，Telegram 默认值放在
`[telegram]`。重试已分配的工作时复用所选策略与音色。CLI 可显式
更改策略选项，或用 `--resynthesize` 开始新的合成版本。

如需使用 md2audio 配置中的音色别名，可通过 `--tts-provider-config FILE`
选择服务配置，通过 `--tts-voice-catalog FILE` 提供 schema_version = 2 的
说话人配置，再依次指定 `--voice-alias NAME`。目录可以同时包含 Edge
和外部预设音色，播报仍由 md2audio 调度。

示例使用 Edge 主持人音色和一个外部嘉宾音色。请替换服务地址、模型、
模型版本和嘉宾音色。模型与音色名称由你的服务决定。
[md2audio 服务配置](https://github.com/RyderFreeman4Logos/md2audio/blob/99a567c223b27d48df11bf567ea89e9970f98c5f/README.md)

```toml
# providers.toml
schema_version = 2

[providers.studio]
profile = "preset"
base_url = "http://127.0.0.1:8000"
model = "approved-preset-model"
model_revision = "deployed-revision"
bearer_token_env = "STUDIO_TTS_TOKEN"
```

```toml
# aliases.toml
schema_version = 2

[speakers.Host]
voice = "zh-CN-YunyangNeural"

[speakers.Guest]
provider = "studio"
voice = "approved-voice"
```

```bash
pod2notion resume EPISODE --translate zh --audio --no-notion \
  --tts-provider-config providers.toml --tts-voice-catalog aliases.toml \
  --voice-alias Host --voice-alias Guest
```

Telegram 在 `[telegram.external_voices]` 使用 `tts_provider_config`、
`tts_voice_catalog` 和 `voice_alias = ["Host", "Guest"]`。新工作读取当前
配置。已有工作保留原路径、配置及别名文件的摘要，以及已确定的音色分配。
md2audio 目前没有可无密钥往返使用的服务配置快照，所以保留旧版配置文件，
并让待完成的工作继续使用相同字节。如果原路径上的配置已修改，请还原旧
文件，或为新配置发起单独的音频版次。已核验的音频可直接复用。
服务配置通过匿名临时文件传给 md2audio，节目缓存只保留必要的摘要和音色分配。
参考条件音色通过单独审核的 `dub` 方案使用。

`dub` 从已保存的 ASR 版次和原始音频准备私有参考。它结合原始词时间、
停顿、标点和逐声道音量判断切分位置。每段使用自身的连续音频，ASR 说话人
标签只用于核对旧译文范围。即使存在停顿也需要实际试听。无间隔换人、未标注的
背景声或重叠发言可能需要人工判断。短于 3 秒、长于 15 秒或带有明确重叠警告的
参考会留在检查清单，生成配音计划时会提示。不会填充静音来凑时长。

```bash
pod2notion dub EPISODE --target zh --authorization-ref APPROVAL_ID
pod2notion dub EPISODE --target zh --authorization-ref APPROVAL_ID --approve-review REVIEW_SHA256
pod2notion dub EPISODE --target zh --authorization-ref APPROVAL_ID --approve-review REVIEW_SHA256 --provider-config provider.toml
```

第一步只做本地准备，输出检查清单路径和 SHA-256。试听参考并确认有权使用和
分享该声音后，使用实际审批记录和对应摘要。可加 `--revision N` 选择 ASR 版次。
默认用 xvector，可重复 `--icl-chunk c000004` 为指定段附上原文，或
`--mode icl` 为每段附上原文。审核摘要绑定目标语言和 ICL 设置。

第二步优先复用范围完全符合的译文，只通过 hymt 翻译其他片段。独立片段的译文
措辞可以与 Markdown 的段落译文不同。它生成 `md2audio.segment-plan.v1`，
私有清单保存采样率、半开原始采样区间、词索引和修订指纹。已有原文、译文和
预设语音继续保存在各自缓存中。带 `--provider-config` 时交给 md2audio
合成，输出名称有 `synthetic-dub` 标记。方案与 provider 配置文件的摘要
共同确定合成版本。相同版本复用已核验的输出；明确传入不同配置时创建独立
版本。收据只保存配置摘要。检查清单保存原解码精度参考，并记录
实际发送的 PCM16 参考及其校验和。8–48 kHz 单声道或双声道不用重采样或
混音。输入已经是 PCM16 时复用原精度参考。其他采样率或声道布局可保留
原精度参考供本地评审。准备阶段使用临时 PCM 文件按采样位置提取参考。

如果需要按匿名说话人查看候选，可离线运行
`pod2notion speaker-references EPISODE --revision N --authorization-ref APPROVAL_ID`。
清单为每个有发言的标签给出 VoiceN、原始词数和连续的参考候选。
独立的说话人候选尽量保留较长的连续发言和短呼吸停顿，优先在约 20–45 秒后的自然停顿处切分。
混合标签、未知标签或有明确重叠的区间会排除出候选，仍会记录未取得候选的
标签。ASR 标签本身无法证明说话人身份。该命令不调用 ASR、hymt 或 md2audio。
候选单独保存在对应版次的 `speaker-references/` 目录中。
如果设置了 `retain_audio = false`，请在 `ingest` 时显式传入
`--speaker-reference-authorization-ref APPROVAL_ID`，在移除源音频缓存前导出候选。
普通导入不会创建候选。源录音文件及原始 ASR 响应仍按各自的既有规则保存。

配置 `speaker_reference_retention_days = 14` 后，可离线运行
`pod2notion speaker-references EPISODE --revision N --prune`。
命令按照候选目录的修改时间清理该版次已到期的本地候选。未设置期限时保留候选。
设为 `0` 可用同一命令清理该版次的候选。清理需要显式执行。

需要把已合成的配音交付给 Telegram 时，运行同一条已审核的 `dub` 命令，
并加上 `--telegram-chat CHAT_ID`。群组可用 `--telegram-topic TOPIC_ID`
限定交付话题。命令输出批准编号。授权请求人可在原节目完成消息下回复
`/dub APPROVAL`。译文已送达时，也可在预设语音合成或上传失败的消息下回复。
重新发送用 `/resend_dub APPROVAL`。只有审核通过且已完成的 MP3 可交付。
Telegram 配音有独立收据、语种和合成标记。参考音频和原文审核清单仅保存在
本地私有目录。

默认提交会生成预设语音，也可随后交付审核通过的配音。新提交时使用
`/pod --no-preset URL`，或在音频附件说明中写 `/pod --no-preset`，即可跳过
预设语音。重试和重新发送沿用该节目的选择。

参考目录位于相应版次的 `dubbing/` 下，不会自动发布。手动清理该目录前先
确认其中保存的审批记录、方案和合成结果是否仍需保留。缺少原片时请恢复匹配
的缓存文件。旧版裁剪版次若缺少精确采样区间，无法生成可验证的来源映射。

Markdown 与 Notion 默认输出 `compact-v3`，译文使用 `translated-v2`。段落定位为 `S00001–S00012` 或 `S00001`。简洁读稿仍保留发布日期、来源、ASR 版次与指纹，以及全文结束标记。原始响应、`segments.json` 和字幕保留时间。`--timestamped` 可显式导出保留时间的紧凑视图（`compact-v2`），`--granular` 输出含逐段时间的 `granular-v2`。这两个选项可用于 `ingest`、`resume` 和 `render`。节目目录中的 `rN/transcript.original.md` 始终保存默认读稿。旧版导出可以从缓存离线重放到新版，维持原有段号与指纹；同一节目重新发布会更新原 Notion 页面。

默认视图在说话人、源音频分片、原生章节、非连续段号、时间回退或 ≥ 2.5 秒停顿处切分。较长段落优先在 700 字符前后 250 字符内选句末，其次选至少 0.75 秒的停顿。1500 字符为硬上限，单个超长原始段仍完整保留。`rN/segment-text.json` 保留每个 ASR 分片的原生词序和空白，以及从既有段号到 UTF-8 字节范围的映射。默认读稿原样保留段内空格，段首尾去空白，CRLF、CR、LF 各显示为一个空格。显式 `--timestamped` 使用旧版段落拼接，方便比较。yt-dlp 提供结构化章节时，原文和译文保留原始章名及映射的段号范围；章节间的空隙也保留。章节和段落的时间可在显式时间视图及本地数据中查阅。

`render` 只读取本地元数据、请求计划及原始 ASR 响应，校验 BLAKE3，然后重新生成文件。移除派生的 Markdown、字幕或 segments.json 后也可重放。它无需账号、网络、源音频或任何外部程序。`--stdout` 输出所选格式的纯正文。生成目录中同名导出会被替换，人工修改请另存。

`pod2notion quality "$episode"` 从同一份原始响应离线生成 `rN/quality.json`。`--revision` 可指定已缓存的版本，`--index 20` 输出最多 20 行按段号索引的复核线索。报告记录原始词序、映射后的时间、段号、两种指纹和 logprob 的可用范围。疑似低置信词、数字、否定词等词形，以及较长的间隔，只作为人工复核候选。旧响应缺少类型或 logprob 时会计入覆盖统计。

### 二次转录复核

`second-pass` 使用当前 ASR 版本对应的缓存原始音频。按原始时间挑出低置信词、数字、否定词、术语形态和可能遗漏的间隔。可用 `--segment S00123` 补充段号，或配合 `--only-segments` 只复核指定段落。默认最多 6 段、合计 60 秒，每段上限 30 秒。预览会列出实际区间、理由、模型和费用上限。

```bash
pod2notion second-pass "$episode" --local-cli /path/to/adapter --local-model model@revision
pod2notion second-pass "$episode" --local-cli /path/to/adapter --local-model model@revision \
  --apply PREVIEW_ID --stdout | your-review-tool
```

本地可执行程序只收到一个 FLAC 路径，返回 JSON `{"text":"…","words":[{"text":"…","start":0.2,"end":0.4,"logprob":-0.1}]}`。词列表、相对于片段的起止时间和 logprob 可省略。请在模型或配置更新后同步更新 `--local-model`。可参考 [本地 Whisper 适配器](benchmarks/whisper_window.py)。

使用 ElevenLabs 时把本地选项换成 `--cloud-model scribe_v3`。显式执行还须提供 `--max-usd`，上限按完整预览计入已提交片段。每次提交单独落盘。重新运行相同预览会复用已完成响应，未知结果会停住。拿到提供方转录 ID 后可用 `--apply PREVIEW_ID --recover-id REQUEST_KEY=PROVIDER_ID` 取回该区间，之后继续执行。该命令从 CLI 手动触发，预算由本次显式限额控制。

完整报告保存在原版本的 `second-pass/` 下，含两份词证据、原始段号和时间、差异及响应哈希。`--stdout` 输出紧凑的差异 JSON。差异可供人工复核，两次结果一致也可能同时识别错。原转录和字幕保持原样。

默认阈值 `--logprob-cutoff -0.4` 接近本机现存 Scribe v3 响应的词 logprob 第 1 百分位。词形线索会命中高置信的词，且可能漏掉真正的识别错误。此阈值尚无带音频真值的 Scribe 样本可估计精确率和召回率。`--gap-seconds` 默认 5 秒，仅计入提交给 ASR 的音频。报告不改变默认转录稿或触发新请求。[ElevenLabs 响应示例](https://elevenlabs.io/docs/api-reference/speech-to-text/get/)

## 中英互译与译文音频

CLI 和 Telegram 默认用免费的 Microsoft Edge TTS 预设音色。我们优先保证朗读忠实于译文。截至 2026 年 12 月，我们缺少足够可靠的证据表明有其他服务能持续提高长篇普通话的朗读忠实度。Edge 也可能读错、漏读或重复文字，普通音频没有经过独立语音复核。保留原声音色的译配需要单独请求。Edge 合成失败时，可以重试或继续使用译文。[研究数据和适用范围](https://github.com/RyderFreeman4Logos/md2audio/issues/30)

```sh
url='https://x.com/miriberkeley/status/2122788506519134377'
pod2notion "$url" --translate zh --no-notion -o ./output
pod2notion "$url" --translate zh --audio --no-notion -o ./output
pod2notion '中文节目URL' --translate en --audio --no-notion -o ./output
```

`--translate` 指定目标语言，`--language` 是源音频的 ASR 语言提示。普通转录与 Notion 发布不会启动 hymt 或 md2audio，未安装这两个工具也可正常运行。只翻译需要 hymt；`--audio` 另外需要 md2audio 和 ffprobe。pod2notion 遵循本机已配置的 hymt / md2audio 后端，本机调用 CLI 并不保证推理完全离线（例如 md2audio 默认使用的 Edge TTS 会联网发送待朗读文本，hymt 亦取决于其自身配置）；当所请求的 hymt 或 md2audio 不可用或执行失败时直接报错退出，保留已完成的上游产物，绝不回退到通用文本 LLM。翻译阶段读取并校验已保存的规范原语言 Markdown（`rN/transcript.original.md`），仅把去转义后的正文段落送给 hymt（来源信息、`## Chapters`、时间戳、段号与结束标记均不参与翻译），输出经过校验的无说话人译文 Markdown（`Schema: translated-v1`，保存为 `rN/translations/<lang>/tN/transcript.md`，同时导出含目标语言和版本标识的 Markdown），保留与原文一致的定位头（`**HH:MM:SS | S00001–S00012**` / `**HH:MM:SS | S00001**`）、双指纹来源信息及文末 `END OF TRANSCRIPT` 校验行。加 `--audio` 后同目录还有对应的 MP3。Notion 继续同步原语言页面；上例的 `--no-notion` 将本次操作限定在本地导出。

`--audio` 读取并校验已保存的译文 Markdown（`tN/transcript.md`），确定性地剥离来源信息、时间戳、段号与结束标记，并过滤原文或译文仅包含 ASR 音频事件标签（如 `[laughing]`、`[indistinct background chatter]`、`(applause)`、`（掌声）`）的纯事件段落（这些段落仍完整保留在译文 Markdown 中，但不会被朗读，也不占用音色名额）。多音色模式通过经过指纹校验的内部匿名 `rN/segments.json` 按段号范围查找原生说话人 ID。同一说话人的所有发言和断点续跑都沿用已分配的音色，说话人 ID 不会写入译文或朗读正文。程序自带 [8 个普通话音色](voices/zh.txt)和 [40 个英语音色](voices/en.txt)。普通话优先使用 `zh-CN-YunyangNeural` 和 `zh-TW-HsiaoChenNeural`，英语优先使用 `en-US-JennyNeural`。其余候选按节目 ID 打乱。每个翻译版本的默认候选顺序保存在 `default-voices.json`。

候选音色足够时，按首次出现顺序给每位说话人分配独立音色。候选音色不足时，按发言量分配优先音色，排名前 N−1 位各用一个音色，其余人共用最后一个。可以按偏好顺序重复传入 `--voice` 提供自选音色。

**维护者推荐的中文双人播客收听配置**（[#67](https://github.com/RyderFreeman4Logos/pod2notion/issues/67)）：主持人／采访者使用台湾普通话女声 `zh-TW-HsiaoChenNeural`（晓臻），嘉宾／受访者使用大陆普通话男声 `zh-CN-YunyangNeural`（云扬）。即使原节目两人都是男性，不同音色也有助于区分对话。这是可选的收听偏好，不是强制默认值，不会改变已有音频版次。

现有默认优先音色组合并不代表主持人与嘉宾的对应关系。即使来源提供可靠的姓名或角色，也只有在使用的工具支持显式说话人映射时才按该信息映射；pod2notion 的 `--voice` 顺序和音色别名本身不是角色映射。不要根据 ASR 匿名标签、首次出现顺序或发言量推断角色、身份或性别。先试听确认主持人对应的音色，若恰好两位有效说话人且两种音色分配相反，使用已有的音色交换功能：

```sh
pod2notion "$url" --translate zh --audio --no-notion \
  --voice zh-CN-YunyangNeural --voice zh-TW-HsiaoChenNeural
# 如需交换上述已生成版次的两种音色，保持原始 --voice 顺序：
pod2notion "$url" --translate zh --audio --swap-voices \
  --voice zh-CN-YunyangNeural --voice zh-TW-HsiaoChenNeural
```

交换要求已有经过校验的译文、音频缓存和明确的双人分配，生成独立的 `.swapped` 音频版次；保留原版及已确定的音色分配，重试或恢复时复用对应缓存，不重新翻译或调用收费 ASR。其他音色仍可自由选择。Telegram 用法见下方 [Telegram transport](#telegram-transport)。

| 参数 | 分配方式 |
| --- | --- |
| `--random-reuse` | 兼容旧命令。默认已启用稳定的音色共享。 |
| `--single-voice` | 全员使用目标语言的首选音色（或一个 `--voice`），直接以纯朗读文本 `speech.md` 调用 `md2audio synth --no-strip --voice`，无需说话人映射，也不读取 `segments.json`。 |

例如，让整期节目都用台湾音色朗读。

```sh
pod2notion "$url" --translate zh --audio --single-voice --voice zh-TW-HsiaoChenNeural --no-notion
```

译文按 ASR 版本、目标语言及规范原语言 Markdown 的分段保存。首次写入翻译版本目录时会在 `source.json` 记录 `asr_fingerprint` 与 `segments_fingerprint`（不匹配时拒绝静默复用），每段译文以规范化正文哈希作为检查点文件名逐段落盘，失败后原样重跑即可接续。已完成的 MP3 与规范化朗读文本及音色设置绑定；仅修改标题或排版格式而不改变规范化正文与音色设置时，重跑或重放均会复用既有 hymt 与 md2audio 缓存，不触发额外翻译、合成或收费 ASR；导出文件被删除或换了输出目录，也能离线从缓存恢复。翻译模式下 `--stdout` 输出译文 Markdown；`--format srt|vtt` 仍可额外导出原片字幕。

### 可选的 Edge 严格语音复核

获得将生成的候选语音上传到 Groq 的授权后，可为 Edge 预设音色启用严格复核。先在 md2audio 中配置并确认免费方案和额度上限，通过 md2audio 进程的环境提供凭据。可使用单音色或原有的多说话人分配。Groq 接收生成的候选语音。

```bash
pod2notion ingest URL --no-notion --translate zh --audio --verify-edge \
  --verification-config /private/md2audio-verification.toml
pod2notion resume-edge-verification /private/path/request.json --verify-offline
```

首次运行会打印私有 `request.json` 的路径。使用该文件继续相同的输入、音色和报告。恢复命令只运行复核和本地导出，可加 `--verify-offline` 仅重放已保存的合成及 ASR 证据。延期返回退出码 4，并在已知时显示最早在线重试时间。到时明确发起重试。退出码 3 表示有片段待审，请检查私有报告。只有 md2audio 的离线报告校验通过后才会导出独立命名的已复核 MP3。复核结论表示候选语音与独立 ASR 在规定规则下相符。

| 想重做的部分 | 参数 |
| --- | --- |
| ASR | `--retranscribe` 新建收费转录版本 |
| 译文 | `--translate zh --retranslate` 新建目标语言的翻译版本，跳过 hymt 缓存 |
| 译文 MP3 | `--translate zh --audio --resynthesize` 复用译文，跳过音频缓存 |

强制重做后如需接续，去掉强制参数再运行。旧版本保存在节目数据目录；同名导出文件在对应的新产物完成后替换。更换音色后直接重跑 `--audio` 即可复用译文。若切换了 hymt 的模型并希望采用新模型的译文，请显式加 `--retranslate`。

## 数据和费用

默认数据目录为 `$XDG_DATA_HOME/pod2notion`，回退到 `~/.local/share/pod2notion`。可用 `--data-dir` 或 `POD2NOTION_DATA_DIR` 修改。将 config.example.toml 按需复制到 `~/.config/pod2notion/config.toml`（支持 XDG_CONFIG_HOME 和 `--config`）。

- 每个节目按 extractor 和稳定媒体 ID 归档到 `episodes/ID/`。输入 URL 在查询本地索引或调用 `yt-dlp` 前先离线规范化（基于 `url` 与 `url-sanitize-core`）：剥离常见追踪、分享与播放偏移参数（如 `utm_*`、`fbclid`、`gclid`、`si`、`t`、`feature`、`pp`、`s`、`ref_src`、`ref_url`）、解包常见跳转链接、去掉 `#fragment` 与默认端口，并对通用 URL 的其余有效查询参数（如 `?id=42&episode=7`）按确定性顺序排序；YouTube 各等价链接（`www.youtube.com`、`m.youtube.com`、`music.youtube.com`、`youtube-nocookie.com`、`youtu.be`、`/shorts/`、`/live/`、`/embed/`、`/v/`）统一规范为 `https://www.youtube.com/watch?v=<ID>`，X/Twitter 推文链接（`x.com`、`twitter.com`、`mobile.twitter.com`、`fxtwitter.com`、`vxtwitter.com`、`fixupx.com`、`fixvx.com`、`/i/status/`、`/i/web/status/` 及尾部 `/video/1`、`/photo/1`、`/analytics`）统一规范为 `https://x.com/i/status/<ID>`。`urls/` 按规范 URL 哈希建立索引，同时兼容旧版原始 URL 别名（命中时自动回填规范别名）、写入发现后的 `metadata.webpage_url` 规范别名，并在已有 `episodes/Youtube-...` 或 `episodes/Twitter-...` 本地缓存时直接按已知媒体 ID 离线命中，确保同一节目的任意等价 URL 都以 0 次额外 `yt-dlp` 与 0 次额外付费 ElevenLabs ASR 复用本地缓存。备份整个数据目录可保留重放和恢复能力。
- `metadata.json` 保存来源信息（含可选的 yt-dlp 原生 `chapters`），`audio.json` 记录下载音频的大小、时长和校验和。默认保留音频。配置 `retain_audio = false` 会在成功后删除节目缓存中的音频，重放仍可使用原始 ASR。
- `r1/plan.json` 固定模型、语言、关键词、音频哈希、分片和时间映射。`r1/part-0000/request.json` 在上传前落盘。`asr.raw.json` 保留成功响应的原始字节和全部字段，旁边的 `blake3.json` 可验证完整性。`segments.json`、`transcript.original.md` 以及 SRT/VTT 字幕均为可重建产物，且 `segments.json` 与字幕保留原始细粒度段号和词级时间轴。Markdown 与 Notion 的文首来源信息和文末结束标记同时写入两个指纹：`ASR fingerprint: blake3:...`（基于 `plan.json` 与各分片 `asr.raw.json` 顺序 BLAKE3 校验和计算的不可变来源指纹，可区分不同数据目录或重跑中同为 `r1` 的不同原始转录结果）和 `Segments fingerprint: blake3:...`（基于规范 `segments.json` 计算的派生分段指纹）；切换 `--granular` 与默认紧凑视图不会改变这两个指纹，也不会触发新的 ASR 调用。每个节目使用独占文件锁。
- 重跑原 URL 会跳过已完成的分片。未知收费状态会停止。若在 ElevenLabs 侧找到了对应转录 ID，使用 `pod2notion URL --recover-id TRANSCRIPTION_ID` 取回第一个待确认分片。核对该 ID 确实属于此段音频。如果必须再次提交，`--retry-unknown` 明确允许该请求再次收费。明确的 4xx 拒绝会保留记录，修正原因后可以恢复。
- `--retranscribe` 发起新的收费转录并保留旧版本。使用 `render ID --revision 1` 可重放旧版本。编辑之前导出的文件请先另存。单个请求能容纳时尽量整集提交，过长或过大时按原时间切分并独立检查点。跨分片的说话人标有分片号，边界处的同一人需要人工确认。
- 默认保留所有停顿。`--vad` 仅裁剪解码后所有声道连续至少 8 秒为数字零的区间，两端各保留 1.5 秒。全静音或分析失败时保留音频。 可整段提交的文件若无法通过 FLAC 保留解码精度，VAD 保留原文件，预览的裁剪秒数及节省金额均为零。请求计划保存原采样率和半开采样范围，字幕映射回原片时间轴。有底噪的节目可能没有节省。可以在配置中设置 `vad = true`，命令行用 `--vad=false` 覆盖该默认值。已生成的请求计划继续使用原设置。

## Notion

按顺序检测具有兼容 `api` 子命令的 `nln`、`ntn`。可运行 `ntn login` 授权。未配置时只做本地导出。若明确指定目的地，发布失败将返回非零退出码，已生成的文件可继续使用。提供账号支持的私有顶层页面为默认目的地；也可指定父页面或有标题属性的数据源。

```sh
pod2notion ingest URL --parent page:UUID
pod2notion URL --parent data-source:UUID
```

`POD2NOTION_PARENT` 和 TOML 的 `parent` 也可指定目的地。恢复时复用已记录的目的地。每个节目绑定一页，默认发布无说话人标注的紧凑段落视图（`compact-v2`），加 `--granular` 可发布无说话人标注的逐段视图（`granular-v2`）。页首为结构化来源信息块（含 `Episode`、`ASR revision`、`ASR fingerprint`、`Schema`、`Segments` 与 `Segments fingerprint`），页尾为单行完整性标记块 `END OF TRANSCRIPT | Episode: ... | Revision: ... | ASR fingerprint: blake3:... | Schema: ... | Segments: ... | Segments fingerprint: blake3:...`。重跑会以本地稿覆盖该页标题和全部正文，包括修复改写的段落、移除多出的块和补齐缺少的段落。把此前已发布的旧版带说话人标注的 `compact-v1` / `granular-v1` Notion 页面迁移为 `compact-v2` 时，直接重跑原 URL（或 `resume` / `--republish`）即可复用本地缓存的 ASR（不产生新的转录费用），原地改写保留块并删除多余旧块，页面 URL 保持不变。请将要保留的手工笔记放在另一页。相同内容直接校验。发布前保存意图，发布后分页读回，逐块比较类型、顺序和完整文本，并校验起止块及段号连续覆盖。若创建应答丢失，会按标题与父级查找页面；追加应答丢失时检查已存在的内容。当远端状态仍不确定时会停下，可稍后再次恢复。`--republish` 要求在同一页完成同步，`--retranscribe` 会创建新的本地 ASR 版本并覆盖同一 Notion 页。

阅读代理可以直接读取页面，但不能仅凭页首与页尾判断全文完整。完整核对步骤如下：先检查页首来源块的 `Episode`、`ASR revision`、`ASR fingerprint`、`Schema`、`Segments` 与 `Segments fingerprint`；若 Markdown 视图截断或缺少正文块，通过 `ntn api v1/blocks/PAGE_ID/children` 的 `next_cursor` 分页（后续请求加 `start_cursor==CURSOR`）拉取全部子块；逐块解析无说话人定位头（`compact-v2` 为 `HH:MM:SS | S00001–S00012` 或 `HH:MM:SS | S00001`，`granular-v2` 为 `S00001 [HH:MM:SS.mmm]`），确认从 `S00001` 到总段数顺序连续覆盖，无缺段、重复、重叠或乱序；最后确认末块为 `END OF TRANSCRIPT | ...` 且其中的 `Episode`、`Revision`、`ASR fingerprint`、`Schema`、`Segments`、`Segments fingerprint` 与页首完全一致。站点地址和访问凭据由相应 CLI 管理。音频和 ASR 参数发送给 ElevenLabs，Notion 接收来源信息和原始语言转录稿。访问控制遵从所选父级。处理私有节目可加 `--no-notion`。

## 外部 Agent 与附带技能

外部 Agent 可以直接读取本地 Markdown 或 Notion 页面进行阅读、讨论与分析，但这些工作属于下游消费，不在 `pod2notion` 的生产链路内。仓库附带可选的 [transcript-translate 技能](skills/transcript-translate/SKILL.md)，可复制该目录到支持 `SKILL.md` 的运行时技能目录（例如 `~/.codex/skills/`）。该技能仅作为 CLI 委托与读回校验指南：指导 Agent 直接调用 `pod2notion` 完成转录、离线重放、`hymt` 翻译和 `md2audio` 音频合成，并在读取本地 Markdown 或 Notion 页面时核对来源字段、双指纹、连续段号覆盖、分页游标与 `END OF TRANSCRIPT` 标记；它明确禁止使用 Agent 自身的通用文本 LLM 来翻译、推断说话人姓名、改写或修复 ASR 原文、生成纠错记录/摘要或猜测章节，当 `hymt` 或 `md2audio` 不可用时只显式报错而不回退到通用文本模型。

## 验证

```sh
just install-hooks
just check
```

等价于依次执行：

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo deny -L error check
cargo test --locked
for feature in telegram-bot telegram-tdlib; do
  cargo clippy --locked --all-targets --no-default-features --features "$feature" -- -D warnings
  cargo test --locked --no-default-features --features "$feature" --test telegram
done
cargo clippy --locked --all-targets --no-default-features -- -D warnings
cargo test --locked --no-default-features
```

仓库使用 `lefthook.yml` 在 `pre-commit` 与 `pre-push` 自动执行分支保护与上述全部门禁。

测试需要 Python 3、FFmpeg 和 ffprobe。CLI 测试在临时 HOME 下模拟下载、ASR、Notion、hymt 与 md2audio，覆盖有结果但应答丢失的创建与追加、分页、重复运行、校验和损坏、无外部命令与无模型凭据时的离线重放，以及各模式外部进程白名单（普通转录/Notion 发布不调用 hymt/md2audio，缺少所请求工具时显式报错且不回退）。音频测试用双声道低音量信号和真实 FFmpeg 验证静音边界和时间映射。

用离线基准检查识别错误和导出保真度。JSON 报告写到 stdout，可读结果写到 stderr。[基准说明](benchmarks/README.md)

```sh
python3 benchmarks/fidelity.py benchmarks/synthetic-v1.json
```

MIRI 样片已在 x86-64 Linux 上完成一次整集转录。原片约 23 分钟，生成 288 段，模型给出 15 个说话人 ID。真实 Notion 页面共 290 块，发布端逐块比对通过，另一读取端也取得连续的 288 个段号。字幕保留原时间轴。中文译文覆盖全部 288 个原始段号。此前生成的共享音色版中，15 个说话人 ID 使用了 8 种普通话音色，57 个音频片段按顺序拼接后的字节与最终 MP3 完全一致，时长约 27 分 51 秒。当前默认策略会给发言量最高的 7 位说话人分配独立音色，其余人共用第 8 个音色。另以双人中文短样本验证了英译稿与 Jenny 朗读。尚未在 ARM64 实机验收。批量接口目前支持单文件 5 GB、标准模式 15 小时；超过单请求预算时本工具按音频尺寸和时长切分。[ElevenLabs 输入限制](https://elevenlabs.io/docs/overview/capabilities/speech-to-text)

节目导出和 Telegram 原文附件使用 yt-dlp 模板 `%(title).70s_%(id)s.%(ext)s`，例如 `节目标题_视频ID.md`、`.srt` 和 `.vtt`。Telegram 中文译文、配音和换声附件用已翻译的节目标题并保留来源 ID。上传文档的中文译文和配音共用单独翻译的文件名，标题翻译失败时保留原名。译文另带目标语言和稳定的译文标识，hymt 标签紧贴扩展名，例如 `节目标题_视频ID.zh.r1-t2-<id>.hymt-v0.1.0.md`。只在保存的生成记录能确认 hymt CLI 版本时显示版本。译文音频另带合成标识，交换音色的版本带有 `.swapped`，分卷音频带有 `.part001-of-003` 这样的序号。推理模型、量化和推理力度需要提供方的实际运行证据。旧缓存按原记录离线重放。缓存和 `render`、`status` 仍以稳定的节目 ID 定位；已有节目可从保存的标题和平台 ID 离线生成新文件名。

## 文档翻译与朗读

`pod2notion doc` 直接读取 UTF-8 Markdown 和 TXT。默认把中文译为英文、英文译为中文，在当前目录生成译文 Markdown 和译文 MP3。语言判断跳过 YAML frontmatter 和围栏代码块；可用 `--to zh` 或 `--to en` 指定目标语言。

```sh
pod2notion doc notes.md                         # 英文原稿的译文示例 notes.zh.<id>.hymt.md
pod2notion doc notes.md --translate -o exports  # 只生成译文
pod2notion doc notes.txt --orig-audio           # 只朗读原文
pod2notion doc talk.docx --all --to en          # 原文 Markdown、原文音频、英文译文、英文音频
```

文档音频朗读 Markdown 中的表格、代码和参考文献，保留标题之后的正文。插图读图注，不读 Base64 编码。原文音频使用源语言的音色，译文音频使用目标语言的音色。用 `--orig-voice`、`--trans-voice` 分别指定，也可在只生成一个音频时用 `--voice`。本地合成使用 `--local-tts` 和数字音色 ID，可加 `--volume`。文档流程调用本地的 hymt、md2audio 和按需使用的 anydoc，无需 ASR 账户。外部工具使用各自配置的后端。

Office、OpenDocument、PDF、RTF、EPUB 和 CSV 先由 `anydoc` 转换。混合 PDF 遇到纯图片页时会尝试用本机 pdftotext 读取全文的文本层，图片里的字不会被朗读。没有文本层的扫描 PDF 默认报错；只有显式使用 `--ocr-hosted`（Telegram 中为 `telegram.doc.ocr_hosted = true`）时才允许 anydoc 将需要 OCR 的文档提交给托管服务。归一化文本、翻译及音频按源文件 BLAKE3 保存于 `DATA/docs/`；可单独用 `--reconvert`、`--retranslate`、`--resynthesize` 重新执行对应阶段。

CLI 和 Telegram 同时请求原文音频和翻译时，文档转换完成后会并行合成原文音频和翻译正文。译文音频使用完成的译文，附件仍按原顺序交付。重试时会复用已成功的步骤。

在已授权的 Telegram 私聊或群里发送文档，默认交付译文和译文音频。可在 `[telegram.doc]` 中设置 `full_delivery_chats = [-1001234567890]`，把示例值换成目标群的负数 ID。此设置不授予访问权限，也不改变其他群和私聊的默认行为。

在指定群里直接发送没有说明的文档，或转发带有普通标题、链接等说明的文档，机器人会在原话题依次发送原文 Markdown、原文音频、译文 Markdown 和译文音频。中文自动译为英文，英文自动译为中文。文档与节目共用队列，跳过 ASR。两份 Markdown 和两段完整音频保存在本地，长音频按 Telegram 上传限制分卷。发送失败后，在原话题重发同一文档并沿用相同选项即可补发剩余附件。

已完成的文档重新发送时，机器人会重新交付，并让 HYMT 正常使用自己的缓存。源文件内容和音色、合成参数相同时直接复用原文音频。译文也按内容哈希复用音频，只有译文或合成设置发生变化时才重新合成。Telegram 重投同一条消息不会重复交付。

需要指定输出时，说明可写 `原文音频`、`译文`、`译文音频`、`全套`，或 `orig-audio`、`translate`、`tr-audio`、`all`，可组合并加上 `--to en` 或 `--to zh`。指定群的 `全套` 包含原文 Markdown，其他聊天的 `全套` 仍交付原文音频、译文和译文音频。如需接收大文件，可以使用下方的 MTProto 配置，单个附件最多 2,000,000,000 字节。使用本地 Bot API 的绝对文件路径时，可在配置中指定该服务专用的文件目录。示例见 `config.example.toml`。

Run `pod2notion "$url" --translate zh --audio --swap-voices` to export an MP3 with `.swapped` before the translator tag. When selecting among earlier castings, specify the two original `--voice` values in their original order. The command requires two distinct anonymous speakers with a verified audio cache. It works after the source audio has been cleaned up.

## Telegram transport

### Resuming translation and Edge audio

For ordinary multi-speaker podcast editions of at least eight passages, HYMT keeps translating while md2audio caches batches of four completed passages. The final render reads the saved, validated Markdown and uses matching speaker, voice, speed and text checkpoints. The bot never sends a speculative batch. An older helper that rejects `--edge-prewarm`, speaker overflow, forced resynthesis, single-voice, local, external and verified modes use the conventional rendering path.

With a helper supporting paced synthesis, pod2notion requests two workers for ordinary multivoice Edge renders. This is a conservative local setting, with no guaranteed service quota. Set `MD2AUDIO_EDGE_CONCURRENCY=1` for serial synthesis and `POD2NOTION_EDGE_PIPELINE=0` to disable prewarming. Keep your XDG data, state and cache directories across restarts. A failed job can resume with `/resume URL` or by resending the original upload with a `/resume` caption. For the CLI, rerun with the same source and voice settings, omitting regeneration flags. A turn interrupted before its checkpoint is saved may be recomputed.

Waiting episodes get their primary audio before optional automatic voice swaps. When the queue has room, the daemon checks for one new arrival before finishing the previous batch of alternates. The original job retains its pinned casting and delivery receipts. A restart after primary delivery can continue the alternate and Notion publication without repeating ASR or transcript translation while the checkpoints remain intact.

When a Telegram episode has exactly two verified anonymous speakers with distinct preset voices, the bot sends the translated audio in both assignments. It sends the initial assignment first and labels the second as “Swapped voices” or “已交换音色”. Both share the same job status and translated transcript. The alternate reuses the verified translation and saved casting. If it fails, use `/resume URL` or repost the original upload with `/resume` to continue the same delivery.

For an older eligible delivery, reply to the translated audio, any of its parts, or the bot's completion message with `/swapvoices`. In groups you can address `/swapvoices@YourBot`. The bot sends the alternate audio using the voices pinned to that delivery. Reply again to resume a failed manual swap. A job created before automatic swapping keeps its original delivery behavior on `/resume`. A fresh delivery with `/resend` uses automatic swapping. Audio sent before casting receipts were introduced can be swapped from the CLI, or after a new Telegram delivery.

For Chinese two-person translated podcasts, the maintainer recommends Taiwanese Mandarin female `zh-TW-HsiaoChenNeural` for the host/interviewer and mainland Mandarin male `zh-CN-YunyangNeural` for the guest/interviewee. Operators may select this pair using the existing configuration (optional; not a new default):

```toml
[telegram]
language = "zh"
voices = ["zh-CN-YunyangNeural", "zh-TW-HsiaoChenNeural"]
single_voice = false
```

Listen to either version to choose which voice assignment fits the host and guest. Both versions use the same transcription and translation.

After admission and any required cost confirmation, the bot sends the full cached title and description before the episode attachments. Long metadata arrives in numbered text messages in the request's topic. If Telegram would rewrite a character, the bot labels the affected field and uses reversible `\u{...}` escapes and `\\` for a literal backslash. Confirmed metadata is skipped on `/resume URL`. If the response was lost and the text arrived, reply to that metadata message with `/resume URL` to record the delivery. The bot sends the translated title and description before the translated transcript, using the configured translation language. These messages use the same delivery receipts.

Timed episodes also send two UTF-8 SubRip documents, `.en.srt` and `.zh.srt`, to the original chat and topic after the translated Markdown. They follow the **original media clock**. ASR segments supply the timings. Within a translated paragraph, cue boundaries are estimated from the original segment lengths and nearby punctuation. Do not use these times to synchronize the synthesized audio. If the source and translated transcript do not cover both languages, HY-MT supplies the missing language from the cached transcript. No extra ASR pass is needed.

For an episode with unreliable ASR timings, an operator can place a matched pair in `rN/subtitles/{en.srt,zh.srt}` alongside `verified.json`. Set `audio_hash` to the revision plan's original audio hash, and `en_sha256` and `zh_sha256` to the file digests. The bot uses the pair together and rejects mismatches.

Each subtitle has its own delivery receipt. Use `/resume` after an interrupted upload or `/resend` for another copy. Swapping voices never sends an extra pair. Document-only jobs have no media clock. Set `subtitles = false` under `[telegram]` to disable subtitle delivery.

When audio needs multiple Telegram attachments, the bot preserves the byte-identical full original or translated input before it uploads the first part. The operator log prints the path under `$XDG_CACHE_HOME/pod2notion/telegram/unsplit/<BLAKE3>/`, with `~/.cache` as the default XDG cache. `[telegram] unsplit_cache_bytes` defaults to 5 GB. Set it to `0` to disable new copies. The cache counts towards `max_data_bytes`, including on a separate volume. When making room for a new copy, the bot evicts the oldest cache entries by modification time. If the full file still cannot fit or fails verification, the upload pauses before sending any new part. `retain_audio = false` still cleans the episode download after delivery. Its cache copy persists until eviction or manual removal from `unsplit/` while the worker is idle.

Only an explicit `pod2notion telegram` command connects to the Bot API. Create a private bot using BotFather's `/newbot` and inject its token as `POD2NOTION_TELEGRAM_TOKEN` through your service's secret environment. Run `pod2notion telegram check` to verify the bot ID and effective upload budget. Both modes use the system curl executable and stream files with multipart uploads.

| Source build flags | Modes |
| --- | --- |
| Default | Hosted (default), local |
| `--no-default-features --features telegram-bot` | Hosted |
| `--no-default-features --features telegram-tdlib` | Local, explicit endpoint required |
| `--no-default-features` | CLI workflows only |

Append these flags to the source install command. Run `just check` for the local feature matrix. The hosted endpoint is https://api.telegram.org and its default budget is 50,000,000 bytes. For local mode configure an existing official `telegram-bot-api --local` server (2,000,000,000 bytes by default). Lower either limit with `max_upload_bytes`. Network errors leave the selected endpoint in effect.

Install and operate the local server separately with your own Telegram application ID and hash. Bind it to loopback, or protect a remote connection with TLS and restricted network access. Multipart works across separate container mounts. Local-mode files still go to Telegram. To move a bot from the hosted API, stop its poller and explicitly call the hosted Bot API's `logOut` method before starting the local server. See the [official deployment and migration instructions](https://github.com/tdlib/telegram-bot-api#usage).

Use `pod2notion telegram prepare-audio SOURCE` to print the ordered playable files offline. It uses the same policy for original downloads and TTS. A fitting MP3 or AAC/M4A keeps its exact bytes. Other compatible streams are remuxed when feasible. The encoder targets 98% of the cap, checks the actual size and adjusts bitrate from measured results (up to three attempts from the source). Stereo is retained by default. Below the quality floor it splits a continuous stream into playable parts, preferring packet copy. Each part is size-checked and decoded, and their combined duration is checked. A very small budget can fail if container overhead or the 512-part limit dominates.

The optional settings in `[telegram.audio]` control the target ratio, codec, channel count and bitrate bounds. Disable `auto_compress` to require unchanged bytes or a lossless remux. Verified derivatives under `DATA/telegram/audio` are keyed by source checksum, policy, budget and encoder-policy version. Original media and TTS stay in their existing locations.

### Run a private delivery bot

Inject the BotFather token into the process environment and configure both numeric allowlists. For a direct conversation the chat ID equals the user's ID. Private messages require both allowlists, or a direct message from the configured owner. The default target language is Simplified Chinese.

```toml
[telegram]
allowed_users = [123456789]
allowed_chats = [123456789]
language = "zh"
```

Start `pod2notion --config /path/to/config.toml telegram run` with the existing pipeline tools on PATH. Send one episode URL. The bot sends the original audio, complete original Markdown, complete translated Markdown, English and Chinese SRT files when enabled, and translated speech, in that order. Each upload completes before the next processing stage starts. Long polling needs no inbound port. `telegram run --once` drains pending jobs, checks for new messages once, processes the accepted batch and exits.

Use `/help` for the audio defaults and recovery commands. The bot uses free Microsoft Edge preset voices by default. Use `/dub` for a separate, approved voice-cloned edition.

To offer strict Edge verification, set `telegram.edge_verification_config` to
the operator's private md2audio free-tier config path. Start a job with
`/pod --verify-edge URL` or use `/pod --verify-edge` as the caption on an
audio upload. This opts in to sending generated candidate speech to Groq
under the bot's existing authorization. In the same authorized chat and
topic, an already completed episode gets a separate strict job using its
confirmed translated Markdown and cached ASR revision. The ordinary job's
receipts and audio stay available.

Use `/resume --verify-edge URL` after the printed retry time, or repost the
same audio in the same topic with `/resume --verify-edge` in its caption.
After completion, `/resend --verify-edge URL` sends another copy of the
verified audio. Keep the report and checkpoint private.

Each accepted attempt gets a fresh status message. In groups it replies to the latest request, including a repeated link or `/resume`. The bot edits that message as it downloads, transcribes, translates, synthesizes, and delivers the result. A worker restart or replay of the same Telegram update reuses the saved status message. Progress includes elapsed time and part or passage counts when available. The same message shows the final result or error. If the status becomes uneditable or a previous edit could still overwrite a newer notice, the bot posts the notice in the original chat or topic and tries to remove the old status. Original attachments use the source title. Translated Markdown and audio use the cached translated title and a label in the target language. The translated audio player shows the translated title followed by the same suffix as the download filename. The bot sends the full title and description in messages before the translated attachments. During file uploads the bot refreshes Telegram's native upload indicator in the destination chat or topic. The bot allows copying and forwarding messages and files subject to the chat's own settings.

The bot also accepts audio attachments, audio sent as a file, and voice notes.
Send `/pod --vad`, `/pod --no-vad`, or `/pod --asr-preview` in the caption.
For a URL, put the flags before the link. A preview shows duration and estimated
ASR cost without submitting audio to ASR. The bot pins the selected VAD default
when it queues a job. To skip preset speech for a new job, send
`/pod --no-preset URL` or use `/pod --no-preset` in the audio caption. Retries
and resends keep that choice. Reply with `/dub APPROVAL` to the original job's
completion message to deliver an approved dub. You can also reply to its preset
synthesis or speech upload failure message after Telegram received the translated
Markdown. Repost an audio attachment in the original topic to retry.
If the bot says a metadata delivery is uncertain, reply to that metadata message
with the same audio. If the message did not arrive, send the same audio with
`/resend` in the caption. If original metadata delivery stopped before the
first ASR request, the bot retries the missing metadata and checks the current
budget and approval policy before transcription. A completed job resends
from its verified cache.

### Large Telegram files

The [hosted Bot API](https://core.telegram.org/bots/api#getfile) limits downloads to 20 MB. To keep cloud polling and use MTProto for larger documents, voice messages and audio, install the Telegram Hub skill and configure its shared Telethon runtime. The helper reads the application credentials from `skillcfg` under `telegram.api_id` and `telegram.api_hash`. Set the existing sections in the worker configuration and restart it when its queue is idle.

```toml
[telegram]
large_file_transfer = "/absolute/path/to/telegram-hub/scripts/tg-transfer"
max_audio_input_bytes = 2000000000

[telegram.doc]
max_document_bytes = 2000000000
```

Keep the original message available until the download completes. The helper fetches only the requested message with the same bot identity. It checks the chat, sender, message, unique document ID and declared size. The worker applies the existing access, queue and storage limits and saves only complete files. Smaller attachments still use the Bot API. With the default 50 MB upload budget, larger Markdown files use the helper and audio keeps its existing splitting policy. A lower operator upload budget is still enforced. The input limit refers to transfer size, and conversion can require additional RAM and disk.

Only configure an executable you trust. The worker passes the bot token and transfer request as JSON on stdin. No extra poller is needed. For downloads the helper returns file bytes on stdout. For uploads it returns a JSON acknowledgement of the chat, topic, message and size. The helper path is fixed at startup. Local Bot API mode uses its own transport instead and accepts `telegram.local_audio_file_root` and `telegram.doc.local_file_root` for absolute paths.

The preview includes removed audio seconds and estimated savings. An accepted job retains its VAD setting across configuration changes and retries.

By default the bot accepts public HTTPS YouTube video and X status links and passes reconstructed platform URLs to yt-dlp. To support other public yt-dlp sites, set `telegram.restricted_downloader` to an absolute executable path. This operator-managed wrapper must accept the yt-dlp argument vector, enforce public-only egress for its process **and all descendants** (DNS changes, redirects, manifests and media requests included), deny access to local/internal resources, and return the usual discovery/download JSON. Use a restricted network namespace or an enforcing egress proxy with direct network access disabled. Merely forwarding to yt-dlp provides no network isolation. Both discovery and download, including source recovery, invoke this same executable. A missing or failing wrapper stops the job. Only HTTP(S) URLs with public DNS names, default ports and no embedded credentials are admitted in this mode. The bot revalidates the discovered source before downloading. Ordinary CLI ingestion retains its own yt-dlp configuration.

Use `telegram.voices`, `single_voice` and `language` for casting. Ranked sharing is on by default when the voice pool runs out. Set `telegram.random_reuse = false` to require a distinct voice per speaker. Explicit `random_reuse = true` is available for multi-voice audio. For md2audio's local backend set `single_voice = true`, `local_tts = true` and optionally `volume = "1.50"` and one numeric voice ID (default 0). The ordinary CLI also accepts `--single-voice --local-tts --volume 1.50` with `--translate LANG --audio`. Local and Edge syntheses have separate caches. To publish the original transcript after delivery, set `telegram.notion_parent` to an authorized private page or data source. Set it to `"workspace"` for private top-level pages if the Notion connection supports them. The initial publication records the destination, and later runs synchronize the same page and send its verified URL.

One worker holds a per-bot lock and uses the CLI's episode locks, ASR request records, translation checkpoints and TTS checksums. Keep the data directory private. The bot stores its polling offset and per-chat job/send receipts under `DATA/telegram/bots/BOT_ID`. It acknowledges an update after saving its job.

After more than 24 hours without updates, the next poll starts at the earliest unconfirmed update. Telegram can assign a lower ID after a week of inactivity. The worker keeps existing jobs and send receipts and compares update IDs within each active sequence. Existing numeric cursor files and job records are read automatically. [Telegram update retention and identifiers](https://core.telegram.org/bots/api#getting-updates)

Send the same link again to resume a failed episode from its checkpoints, including confirmed uploads. Canonical URL variants refer to the same job. A repeat while queued, waiting for approval or complete reports the current status. In a batch, these jobs are skipped so the remaining links can proceed. Use `/resume URL` to request a cancelled job again. Metadata with an uncertain delivery still requires a reply to the original metadata message.

The bot checks the ASR revision before resuming. If a separate transcription changed it, or an older receipt cannot establish the original revision, delivery stops to avoid paying twice or mixing editions.

Use `/pod URL` to regenerate and redeliver a completed episode from a complete ASR cache. This uses the current renderer, skips ElevenLabs and synchronizes the existing Notion page when publication is enabled. After a crash, restart the poller. For unknown ASR outcomes use the ordinary CLI's `resume EPISODE --recover-id ID --recover-only --no-notion` with the known provider ID before resuming delivery. The bot never sets the paid retry or retranscription flags. A discarded original is fetched again and must match its saved hash. `retain_audio = false` removes the source after successful processing and delivery.

If you configured `random_reuse = false` and TTS stops because the voice pool ran out, use `/resume --random-reuse URL` to share voices or `/resume --single-voice URL` to use one voice for that job. Both commands require a complete ASR cache and skip confirmed attachments.

`/resend URL` explicitly requests another delivery and reuses recorded Telegram file IDs for parts with the same filename. Legacy translated attachments receive their new names on resend. For an earlier delivery, this also resends the localized metadata from its cache. With the ASR and edition caches intact, it uses the existing transcription and audio. A crash or lost reply between Telegram accepting a message and the local receipt being saved can duplicate that message. If a duplicate completion message does not accept `/swapvoices`, reply to the translated audio. Confirmed parts are skipped on resume. The client retries a rate-limited request once when Telegram asks it to wait up to five seconds. Longer delays return an error so episode locks can be released. If the server rejects the first audio part as oversized, the adapter retries preparation from the source with `retry_upload_bytes` (default 80% of the budget). For an oversized Markdown document, increase the upload budget or switch to a local server. A later audio part rejection stops the job; lower the configured budget and explicitly resend to restart the set in order.

`max_queued` bounds pending jobs (default 8). `max_jobs` also bounds retained history (default 128). With the worker stopped, archive completed job records outside its jobs directory to accept new episodes once history fills. Archiving removes the corresponding delivery deduplication record. `max_data_bytes` defaults to 20,000,000,000 bytes across the data directory. It gates admission and stage transitions, limits the requested download size, and bounds publication of delivery derivatives. External encoders, provider checkpoints and temporary downloads can consume additional space during a stage. Use a dedicated quota-limited volume for a hard filesystem ceiling. Preserve ASR checkpoints when reclaiming space.

### Owner groups, spending and approvals

Set `telegram.owner_user_id` to your numeric Telegram ID and start a private chat with the bot so it can send you approval requests. Configuring the owner enables requests in groups they created. Set `allow_owner_groups = false` to keep delivery private. Without an owner ID, the bot accepts only allowlisted private chats. The bot verifies your creator status with Telegram and verifies it again before every new paid ASR submission. Telegram guarantees the membership lookup for other users when the bot is a group administrator. [Bot API membership checks](https://core.telegram.org/bots/api#getchatmember)

Send up to 16 distinct public episode URLs in a single Telegram message. Separate links with spaces or newlines. Blank lines and duplicate URL variants are ignored. The bot keeps the first occurrence order and replies to the original message in the same topic. The entire batch must fit the configured queue, history and user limits. Use `/resume` and `/resend` with one URL at a time.

For remote agents, the [optional MCP gateway](mcp/README.md) accepts batches over HTTPS with a separate Bearer key, an operator-selected Telegram group and a shared five-hour daily allowance. Check with `pod2notion telegram mcp credits`. Only the local operator can run `pod2notion telegram mcp reset`.

In a group, send `/pod URL` or `/pod@YourBot URL`. Bare links work when Telegram delivers ordinary group messages to the bot. Replies are attached to the request. Group Notion publication requires both `group_notion_publish = true` and an explicit `notion_parent`. With publication enabled, the group receives the resulting link. Each non-owner can have two pending requests by default, including requests waiting for approval.

When a new transcription exceeds three hours, the bot shows the estimated price and asks the requester or owner to send `/confirm ID` or `/cancel ID`. You can also reply directly to the current confirmation message with just `/confirm` or `/cancel`. It checks the metadata before download when duration is available and checks the measured audio duration before submission. Fully cached transcripts skip these checks. Tickets expire after one hour.

The daily automatic budget is USD 3 and the default estimate is USD 0.20 per audio hour. Set `daily_budget_usd` and `asr_usd_per_hour` to match your plan. A non-owner request above budget pauses for a single owner `/approve ID` or `/reject ID`, including long episodes. Use your private chat or post under your own identity in the requesting group. Setting the budget to zero requests owner approval for every new non-owner submission. The owner's own requests bypass the budget gate and still count toward spend.

Use `/budget` to view today's estimate. The ledger at `DATA/telegram/bots/BOT_ID/ledger.json` counts submitted parts once per episode and revision, using the host's local date. An unknown provider outcome keeps the estimate reserved. The ledger estimates charges using the configured rate. Your provider invoice determines actual charges.

Edit the usual XDG config or the file passed to `--config` to change limits, admission, translation, publication and delivery settings at the next poll or queue drain. Invalid edits keep the last valid configuration. Changes to `mode`, `endpoint` or `data_dir` take effect after a service restart.
