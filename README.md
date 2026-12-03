# pod2notion

把一集节目的 HTTP(S) 链接交给 yt-dlp，使用 ElevenLabs Scribe 做原语言转录与说话人分离，保存原始 JSON、带时间戳的 Markdown，并可发布到 Notion。可选用本机的 hymt 中英互译，再用 md2audio 朗读译文。pod2notion 从 PATH 启动这些独立的 CLI 进程，Notion 同步也通过 `nln api` 或 `ntn api` 完成。

## 项目架构与设计边界

> 以下是项目的目标架构（[#14](https://github.com/RyderFreeman4Logos/pod2notion/issues/14)）。现有版本已实现主要下载、转录、渲染、翻译、音频合成与发布流程；以 Markdown 为阶段接口、取消公开说话人标注等调整尚待实现。下方使用说明描述当前版本的实际行为。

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
- **不推断说话人身份**：目标默认 Markdown 与 Notion 不标注说话人姓名、角色或匿名 ID；保留 ASR 原生 diarization 作为内部元数据，可用于段落边界和可选多音色朗读。不需要语义推断或姓名映射。
- **确定性与保真度**：保留全部转录正文、时间定位、段号覆盖和原生章节（若存在）。禁止自动纠错、摘要、润色、生成章节或其他语义加工；来源与派生版本应可验证，格式转换不能改变正文。
- **成本与职责边界**：正常流程不调用通用文本 LLM，不引入 Agent 运行时或通用模型服务。翻译与 TTS 使用现有 hymt、md2audio 配置；本机调用 CLI 不等于其后端一定离线。外部 Agent 是产物的消费者，而不是生产流程的必需阶段。
- **独立重放与缓存**：各阶段保存产物及必要的校验信息，后续阶段从已完成的上游产物恢复；改变导出格式或重新发布不得隐式触发收费 ASR。优先复用现有检查点机制，不引入新的工作流引擎、数据库或多余的中间格式。

相关实现任务：[#10](https://github.com/RyderFreeman4Logos/pod2notion/issues/10)（取消公开说话人标注）、[#11](https://github.com/RyderFreeman4Logos/pod2notion/issues/11)（职责边界）、[#12](https://github.com/RyderFreeman4Logos/pod2notion/issues/12)（来源与保真度）、[#13](https://github.com/RyderFreeman4Logos/pod2notion/issues/13)（原生章节边界）、[#14](https://github.com/RyderFreeman4Logos/pod2notion/issues/14)（Markdown 阶段接口）。

## 安装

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

## 转录、恢复与重放

```sh
pod2notion 'https://x.com/miriberkeley/status/2122788506519134377' -o ./output
pod2notion ingest 'https://example.org/episode' --no-notion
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

Markdown 与 Notion 默认采用紧凑段落视图（`compact-v1`）：在不改动原始 `segments.json` 与字幕段号的前提下，按确定性规则无损合并相邻的同说话人段落（遇到说话人变化、分片说话人前缀变化、非连续段号、时间回退或 ≥ 2.5 秒停顿时切分；句末标点后达到 700 字符软切分，达到 1500 字符硬切分，超长单段仍完整保留）。跨段拼接采用 CJK 感知空白规范化：相邻 CJK 汉字、假名或全角标点之间不插入空格，其余边界使用单个 ASCII 空格。每段保留 `HH:MM:SS | 说话人 | S00001–S00012`（单段为 `S00001`）定位头。传入 `--granular` 可在 `ingest`、`resume` 或 `render` 时输出旧版逐段视图（`granular-v1`）；无论是否传入 `--granular`，节目目录下的 `rN/transcript.original.md` 始终保存规范的紧凑视图，`-o/--output-dir`、`--stdout` 与本次 Notion 发布则按请求的视图生成。

当 yt-dlp 提供结构化原生章节（`chapters`）时，章节会保存在 `metadata.json`，Markdown 与 Notion 会在来源信息与 `Full transcript` 之间自动插入 `Chapters` 索引（格式为 `- HH:MM:SS 标题 (S00001–S00005)`，Notion 侧按 1500 字符紧凑合块）；没有原生章节时不输出该节，也不会从简介文本猜测章节。

### 说话人映射（可选）

如果需要把模型给出的 `speaker_0`、`speaker_2` 等原始标签展示为已核实姓名/角色，或把同一人的多个分段 ID 合并为同一 TTS 音色，可在节目版本目录放置 `rN/speakers.toml`（自动加载），或在 `ingest`、`resume`、`render` 及 URL 快捷命令中传入 `--speakers PATH`（优先于自动加载）：

```toml
episode = "Youtube-5iSl7R6DtaE-be30ee9e0051"
revision = "r1"

[speakers.speaker_0]
name = "John Greer"
role = "host"                 # 可选
voice = "zh-CN-YunxiNeural"   # 可选 Edge 音色短名
evidence = "Introduces himself in S00006"  # 可选说明

[[overrides]]
speaker = "speaker_6"
start_segment = 363
end_segment = 364
name = "Audience Q1"
role = "audience"             # 可选
voice = "zh-TW-HsiaoYuNeural" # 可选
```

映射严格绑定 `episode` 与 `revision`（例如 `--retranscribe` 生成 `r2` 后会拒绝旧的 `r1` 映射），且拒绝未知字段、空条目、名称/角色中的换行或 `|`、重叠的同说话人段号范围以及同一 `name` 的冲突 `voice`。启用映射后，`segments.json`、SRT/VTT 原始说话人 ID 和 `Source fingerprint` 保持不变；Markdown、Notion 与译文在标签中保留原始 ID（如 `John Greer (host; speaker_0)`，多片前缀 `part2-speaker_0` 原样保留且不跨分片猜测），页首来源信息增加 `Speaker mapping: blake3:...`。紧凑段落绝不跨原始说话人合并，但会在 `[[overrides]]` 边界自动切分；未提供映射时输出与此前逐字节一致。

`render` 只读取本地元数据、请求计划及原始 ASR 响应，校验 BLAKE3，然后重新生成文件。移除派生的 Markdown、字幕或 segments.json 后也可重放。它无需账号、网络、源音频或任何外部程序。`--stdout` 输出所选格式的纯正文。生成目录中同名导出会被替换，人工修改请另存。

## 中英互译与译文音频

```sh
url='https://x.com/miriberkeley/status/2122788506519134377'
pod2notion "$url" --translate zh --no-notion -o ./output
pod2notion "$url" --translate zh --audio --random-reuse --no-notion -o ./output
pod2notion '中文节目URL' --translate en --audio --no-notion -o ./output
```

`--translate` 指定目标语言，`--language` 是源音频的 ASR 语言提示。只翻译需要 hymt；`--audio` 另外需要 md2audio 和 ffprobe。译文交给当前 hymt 配置的后端，音频由 md2audio 的 Edge TTS 合成。译文保存为 `ID.zh.md` 或 `ID.en.md`，用原片时间和段号范围标记每次说话。加 `--audio` 后同目录还有对应的 MP3。Notion 继续同步原语言页面；上例的 `--no-notion` 将本次操作限定在本地导出。

默认给每个说话人 ID 分配一个独占音色，同一 ID 的所有发言和断点续跑都沿用这个音色。按说话人首次出现的顺序，中文前两位使用 `zh-CN-YunyangNeural` 和 `zh-TW-HsiaoChenNeural`，英文首位使用 `en-US-JennyNeural`。其余候选按节目 ID 打乱。程序自带 [8 个普通话音色](voices/zh.txt)和 [40 个英语音色](voices/en.txt)。每个翻译版本的默认候选顺序保存在 `default-voices.json`。原文仅包含 ASR 音频事件标签（如 `[laughing]`、`[indistinct background chatter]`、`(applause)`）的纯事件轮次仍完整保留在译文 Markdown 中，但不会写入 TTS 对话稿，也不计入说话人音色名额。若提供了 `speakers.toml`，映射到同一 `name` 的多个原始说话人 ID（如 `speaker_0` 与 `speaker_2`）自动共享一个音色名额（仅写 `role` 而不写 `name` 不会合并）；显式指定的 `voice` 会直接生效（同 `name` 条目自动继承）且不占用默认/CLI 音色池，未指定 `voice` 的说话人优先从剩余可用音色池分配；仅有整说话人映射而无 `[[overrides]]` 时会完全复用已缓存的 `hymt` 译文。

说话人多于候选音色时，程序保存译文，在启动 md2audio 前报错退出。即使已有旧版共享音色的 MP3，也会先检查本次分配。可以重复传入 `--voice` 指定一组足够大的候选音色，或选用以下一种方式。

| 参数 | 分配方式 |
| --- | --- |
| `--random-reuse` | 按顺序为前几位分配不同音色，音色用完后为每位新增说话人从候选中随机选一次。重跑同一节目可复现分配。 |
| `--single-voice` | 全员使用目标语言的首选音色。加一个 `--voice` 可指定音色。 |

例如，让整期节目都用台湾音色朗读。

```sh
pod2notion "$url" --translate zh --audio --single-voice --voice zh-TW-HsiaoChenNeural --no-notion
```

译文按 ASR 版本、目标语言及原文分块保存。每块覆盖同一说话人的至多 12 个相邻字幕段。首次运行时逐块落盘，失败后原样重跑即可接续。已完成的 MP3 与译文及音色映射绑定；导出文件被删除或换了输出目录，也能从缓存恢复。翻译模式下 `--stdout` 输出译文 Markdown；`--format srt|vtt` 仍可额外导出原片字幕。

| 想重做的部分 | 参数 |
| --- | --- |
| ASR | `--retranscribe` 新建收费转录版本 |
| 译文 | `--translate zh --retranslate` 新建目标语言的翻译版本，跳过 hymt 缓存 |
| 译文 MP3 | `--translate zh --audio --resynthesize` 复用译文，跳过音频缓存 |

强制重做后如需接续，去掉强制参数再运行。旧版本保存在节目数据目录；同名导出文件在对应的新产物完成后替换。更换音色后直接重跑 `--audio` 即可复用译文。若切换了 hymt 的模型并希望采用新模型的译文，请显式加 `--retranslate`。

## 数据和费用

默认数据目录为 `$XDG_DATA_HOME/pod2notion`，回退到 `~/.local/share/pod2notion`。可用 `--data-dir` 或 `POD2NOTION_DATA_DIR` 修改。将 config.example.toml 按需复制到 `~/.config/pod2notion/config.toml`（支持 XDG_CONFIG_HOME 和 `--config`）。

- 每个节目按 extractor 和稳定媒体 ID 归档到 `episodes/ID/`。原始 URL 单独建立本地索引。备份整个数据目录可保留重放和恢复能力。
- `metadata.json` 保存来源信息（含可选的 yt-dlp 原生 `chapters`），`audio.json` 记录下载音频的大小、时长和校验和。默认保留音频。配置 `retain_audio = false` 会在成功后删除节目缓存中的音频，重放仍可使用原始 ASR。
- `r1/plan.json` 固定模型、语言、关键词、音频哈希、分片和时间映射。`r1/part-0000/request.json` 在上传前落盘。`asr.raw.json` 保留成功响应的原始字节和全部字段，旁边的 `blake3.json` 可验证完整性。`segments.json`、`transcript.original.md` 以及 SRT/VTT 字幕均为可重建产物，且 `segments.json` 与字幕保留原始细粒度段号和词级时间轴。Markdown 与 Notion 的文首来源信息和文末结束标记都会写入基于规范 `segments.json` 计算的 `Source fingerprint: blake3:...`。每个节目使用独占文件锁。
- 重跑原 URL 会跳过已完成的分片。未知收费状态会停止。若在 ElevenLabs 侧找到了对应转录 ID，使用 `pod2notion URL --recover-id TRANSCRIPTION_ID` 取回第一个待确认分片。核对该 ID 确实属于此段音频。如果必须再次提交，`--retry-unknown` 明确允许该请求再次收费。明确的 4xx 拒绝会保留记录，修正原因后可以恢复。
- `--retranscribe` 发起新的收费转录并保留旧版本。使用 `render ID --revision 1` 可重放旧版本。编辑之前导出的文件请先另存。单个请求能容纳时尽量整集提交，过长或过大时按原时间切分并独立检查点。跨分片的说话人标有分片号，边界处的同一人需要人工确认。
- 默认保留所有停顿。`--vad` 启用保守的静音检测，仅裁剪所有声道连续至少 8 秒、低于 −120 dB 的区间，两端各保留 1.5 秒。保留区间写入请求计划，导出的字幕映射回原片时间轴。有底噪的节目可能几乎没有节省。

## Notion

按顺序检测具有兼容 `api` 子命令的 `nln`、`ntn`。可运行 `ntn login` 授权。未配置时只做本地导出。若明确指定目的地，发布失败将返回非零退出码，已生成的文件可继续使用。提供账号支持的私有顶层页面为默认目的地；也可指定父页面或有标题属性的数据源。

```sh
pod2notion ingest URL --parent page:UUID
pod2notion URL --parent data-source:UUID
```

`POD2NOTION_PARENT` 和 TOML 的 `parent` 也可指定目的地。恢复时复用已记录的目的地。每个节目绑定一页，默认发布紧凑段落视图（`compact-v1`），加 `--granular` 可发布旧版逐段视图（`granular-v1`）。页首为结构化来源信息块（含 `Episode`、`ASR revision`、`Schema`、`Segments` 与 `Source fingerprint`），页尾为单行完整性标记块 `END OF TRANSCRIPT | Episode: ... | Revision: ... | Schema: ... | Segments: ... | Source fingerprint: blake3:...`。重跑会以本地稿覆盖该页标题和全部正文，包括修复改写的段落、移除多出的块和补齐缺少的段落。把此前已发布的旧版逐段 Notion 页面迁移为默认紧凑视图时，直接重跑原 URL（或 `resume` / `--republish`）即可复用本地缓存的 ASR（不产生新的转录费用），原地改写保留块并删除多余旧块，页面 URL 保持不变。请将要保留的手工笔记放在另一页。相同内容直接校验。发布前保存意图，发布后分页读回，逐块比较类型、顺序和完整文本，并校验起止块及段号连续覆盖。若创建应答丢失，会按标题与父级查找页面；追加应答丢失时检查已存在的内容。当远端状态仍不确定时会停下，可稍后再次恢复。`--republish` 要求在同一页完成同步，`--retranscribe` 会创建新的本地 ASR 版本并覆盖同一 Notion 页。

阅读代理可以直接读取页面，但不能仅凭页首与页尾判断全文完整。完整核对步骤如下：先检查页首来源块的 `Episode`、`ASR revision`、`Schema`、`Segments` 与 `Source fingerprint`；若 Markdown 视图截断或缺少正文块，通过 `ntn api v1/blocks/PAGE_ID/children` 的 `next_cursor` 分页（后续请求加 `start_cursor==CURSOR`）拉取全部子块；逐块解析定位范围（`compact-v1` 为 `S00001–S00012` 或 `S00001`，`granular-v1` 为 `S00001`），确认从 `S00001` 到总段数顺序连续覆盖，无缺段、重复、重叠或乱序；最后确认末块为 `END OF TRANSCRIPT | ...` 且其中的 `Episode`、`Revision`、`Schema`、`Segments`、`Source fingerprint` 与页首完全一致。站点地址和访问凭据由相应 CLI 管理。音频和 ASR 参数发送给 ElevenLabs，Notion 接收来源信息和原始语言转录稿。访问控制遵从所选父级。处理私有节目可加 `--no-notion`。

## 自己的 agent 与 md2audio

把离线 Markdown 或 Notion 链接交给所选模型即可纠错、分析或翻译。仓库附带可选的 [transcript-translate 技能](skills/transcript-translate/SKILL.md)，可复制该目录到支持 SKILL.md 的运行时技能目录（例如 `~/.codex/skills/`）。它要求检查全篇段号覆盖，单独保存中文稿和纠错记录，并可在用户要求时用现有 md2audio 生成朗读文件。

## 验证

```sh
just install-hooks
just check
```

等价于依次执行：

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo deny -L error check
cargo test --locked
```

仓库使用 `lefthook.yml` 在 `pre-commit` 与 `pre-push` 自动执行分支保护与上述全部门禁。

测试需要 Python 3、FFmpeg 和 ffprobe。CLI 测试在临时 HOME 下模拟下载、ASR 和 Notion，包括有结果但应答丢失的创建与追加、分页、重复运行、校验和损坏以及无外部命令时的离线重放。音频测试用双声道低音量信号和真实 FFmpeg 验证静音边界和时间映射。

MIRI 样片已在 x86-64 Linux 上完成一次整集转录。原片约 23 分钟，生成 288 段，模型给出 15 个说话人 ID。真实 Notion 页面共 290 块，发布端逐块比对通过，另一读取端也取得连续的 288 个段号。字幕保留原时间轴。中文译文覆盖全部 288 个原始段号。此前生成的共享音色版中，15 个说话人 ID 使用了 8 种普通话音色，57 个音频片段按顺序拼接后的字节与最终 MP3 完全一致，时长约 27 分 51 秒。本期按当前默认分配会在合成前提示音色不足。另以双人中文短样本验证了英译稿与 Jenny 朗读。尚未在 ARM64 实机验收。批量接口目前支持单文件 5 GB、标准模式 15 小时；超过单请求预算时本工具按音频尺寸和时长切分。[ElevenLabs 输入限制](https://elevenlabs.io/docs/overview/capabilities/speech-to-text)
