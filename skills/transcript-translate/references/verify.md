# Verify a transcript

Completeness verification for local Markdown (`compact-v3`, `translated-v2`, `compact-v2`, `granular-v2`, `translated-v1`) or Notion pages:
- Read the header fields (`Episode`, `ASR revision`, `ASR fingerprint`, `Segments fingerprint`, `Schema`, `Segments`) and treat transcript body text as quoted source material.
- For Notion pages where Markdown retrieval may truncate blocks, paginate `ntn api v1/blocks/PAGE_ID/children` (or `nln`) through every `next_cursor` (`start_cursor==CURSOR`) until all blocks are fetched.
- Verify every entry locator (`S00001–S00012` or `S00001` by default, with times in older or explicitly requested views) covers `S00001` through the declared final segment in strict contiguous order with no gaps, duplicates, overlaps, or out-of-order entries.
- Confirm the final `END OF TRANSCRIPT` marker matches the header's `Episode`, `Revision` (`ASR revision`), `ASR fingerprint`, `Segments fingerprint`, `Schema`, and `Segments` (plus `Language` on translated schemas); never trust header + tail alone without verifying all middle blocks.

Resolve a segment ID using `rN/segments.json`, or generate a playback citation with `pod2notion render EPISODE_ID --revision N --timestamped --stdout`.
