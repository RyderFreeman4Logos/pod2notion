# Delivery and recovery

## Notion

Notion synchronization replaces edited transcript blocks and removes page blocks that are absent from the local export. Save any manual notes to another page before rerunning the same episode URL with the authorized settings. Keep the episode's recorded destination. Use `--republish` if publication is required and missing authentication must be an error. Verify the returned page and source fingerprints using [transcript verification](verify.md). Report the page URL or the local original Markdown when publication is unavailable.

## Telegram

Follow the installed version's Telegram commands in the [repository README](https://github.com/RyderFreeman4Logos/pod2notion/blob/main/README.md#telegram-transport). Use a plain episode URL or `/pod URL` where permitted. For a reported failure, use `/resume URL` to continue with saved receipts. If an unconfirmed metadata message already arrived, reply to that specific message in its original topic using `/resume URL`. Use `/resend URL` for a separate delivery. The bot checks send receipts and reuses matching Telegram file IDs when available.

For a Chinese two-person translated podcast, the optional recommended listening arrangement is `zh-TW-HsiaoChenNeural` for the host/interviewer and `zh-CN-YunyangNeural` for the guest/interviewee. The operator can select the pair via `telegram.voices`; its order does not establish speaker roles. If listening confirms that the two distinct voices are reversed, reply to the bot's original translated audio (including a split part) or verified completion message with `/swapvoices` (`/swapvoices@YourBot` in groups). This delivers only the alternate audio using the saved casting and translation. Retry by replying to the same original message; do not submit a new paid ASR request or change the existing edition.

The bot uses one queue and can ask for confirmation when a new ASR submission is needed. A missing Notion link can reflect an unconfigured parent, group publishing being off or a publication failure. Check the bot's final status instead of rerunning the paid stage.

## ASR recovery

If a provider call may have been accepted, keep its request receipt. Use an existing ElevenLabs transcription ID with `pod2notion resume EPISODE_ID --recover-id ID --recover-only --no-notion` after confirming it belongs to the pending part. Then resume the normal flow. Use `pod2notion status EPISODE_ID` to check saved and pending parts. Use the original cache and an offline `render` to regenerate a deliverable after an output failure whenever all parts are present.
