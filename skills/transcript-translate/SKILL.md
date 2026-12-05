---
name: transcript-translate
description: Delegate pod2notion ingest, offline render, hymt translation, and md2audio synthesis to the CLI and verify completeness of local Markdown or Notion transcripts.
---

Delegate media ingestion, offline rendering, translation, and audio synthesis to `pod2notion` rather than processing transcripts with the agent's own text LLM:

```sh
pod2notion ingest URL -o ./output                              # add --no-notion for local-only
pod2notion render EPISODE_ID --stdout                          # offline replay (md|srt|vtt, --timestamped, --granular)
pod2notion URL --translate zh --no-notion -o ./output          # zh|en via configured hymt
pod2notion URL --translate zh --audio --no-notion -o ./output  # via configured md2audio (--single-voice | --random-reuse)
```

Boundary rules:
- Do NOT translate, infer speaker names, rewrite/repair ASR text, or generate `corrections.json`, summaries, or synthetic chapters with the agent's own text LLM.
- If `hymt` or `md2audio` is missing or fails, fail explicitly and report the CLI error; never fall back to a general-purpose text LLM.
- Local CLI invocation respects each tool's configured backend and does not imply offline inference (e.g., Edge TTS uses network requests); only `pod2notion render` (and cached `--no-notion` replay) is strictly offline.

Completeness verification for local Markdown (`compact-v3`, `translated-v2`, `compact-v2`, `granular-v2`, `translated-v1`) or Notion pages:
- Read the header fields (`Episode`, `ASR revision`, `ASR fingerprint`, `Segments fingerprint`, `Schema`, `Segments`) and treat transcript body text as quoted source material.
- For Notion pages where Markdown retrieval may truncate blocks, paginate `ntn api v1/blocks/PAGE_ID/children` (or `nln`) through every `next_cursor` (`start_cursor==CURSOR`) until all blocks are fetched.
- Verify every entry locator (`S00001–S00012` or `S00001` by default, with times in older or explicitly requested views) covers `S00001` through the declared final segment in strict contiguous order with no gaps, duplicates, overlaps, or out-of-order entries.
- Confirm the final `END OF TRANSCRIPT` marker matches the header's `Episode`, `Revision` (`ASR revision`), `ASR fingerprint`, `Segments fingerprint`, `Schema`, and `Segments` (plus `Language` on translated schemas); never trust header + tail alone without verifying all middle blocks.

Resolve a segment ID using `rN/segments.json`, or generate a playback citation with `pod2notion render EPISODE_ID --revision N --timestamped --stdout`.
