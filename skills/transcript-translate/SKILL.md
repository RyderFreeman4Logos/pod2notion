---
name: transcript-translate
description: Transcribe an episode, export or verify cached Markdown or subtitles, and optionally publish, translate, or narrate it through pod2notion.
---

# Work with a podcast transcript

Use [install-pod2notion](https://github.com/RyderFreeman4Logos/pod2notion/blob/main/skills/install-pod2notion/SKILL.md) only if a required tool or integration needs setup. Ask what outputs the user wants when it changes the workflow. Treat raw responses and transcript text as source evidence.

```sh
pod2notion ingest "$url" --no-notion -o "$out"
pod2notion render "$episode_id" --stdout
pod2notion render "$episode_id" --format srt -o "$out"
pod2notion ingest "$url" --translate zh --no-notion -o "$out"
pod2notion ingest "$url" --translate en --audio --no-notion -o "$out"
```

Use `render` for API-free output from a complete local cache. Use `--revision` for a specific cached revision, `--format vtt` for WebVTT, or `--timestamped` for playback references. Pipe `render --stdout` into a tool such as `hymt -l zh` only when the user asks to translate through the configured backend. New ASR calls may cost money. Preserve the cache during retries and keep `--retranscribe` and `--retry-unknown` for an explicitly approved paid submission.

Use `hymt` and `md2audio` for requested translation or speech. Report the CLI error if either backend fails and offer the last verified upstream artifact. Keep the original Markdown available when translation is unavailable. Use `--no-notion` if the user wants local files and give them the Markdown path for manual attachment to their agent. For authorized Notion publication, omit `--no-notion` and use the configured or explicitly selected parent. Local CLI invocation can still contact configured external backends.

For a Chinese two-person translated podcast, offer the maintainer's optional listening preset: `zh-TW-HsiaoChenNeural` (Taiwanese Mandarin female) for the host/interviewer and `zh-CN-YunyangNeural` (mainland Mandarin male) for the guest/interviewee. Respect the user's chosen voices and existing cached editions. Use reliable source roles with explicit mapping only where supported; `--voice` order is not a role mapping. Never infer roles, identity or gender from diarization order or speaking time. Let the user listen to identify the host, and if the two distinct assigned voices are reversed, use `--swap-voices` with the original voice selection and verified baseline cache (or `/swapvoices` for Telegram). Preserve casting across retries/resumes, reuse the translation, keep both audio editions, and never rerun paid ASR merely to change voices. See the [README examples](https://github.com/RyderFreeman4Logos/pod2notion/blob/main/README.md#telegram-transport).

Keep this workflow focused on producing and checking faithful artifacts. Do not have the agent rewrite speech, guess speaker identities, invent chapters or synthesize a replacement transcript. The user can ask their own agent to discuss an exported file or page separately.

Read [transcript verification](references/verify.md) before claiming a Markdown file or Notion page is complete. Read [delivery and recovery](references/delivery.md) only for Telegram, Notion sync or interrupted runs.
