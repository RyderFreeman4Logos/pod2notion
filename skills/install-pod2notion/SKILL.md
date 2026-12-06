---
name: install-pod2notion
description: Install or update pod2notion and configure its optional Notion, translation, speech, and Telegram integrations on the user's machine.
---

# Install pod2notion

Identify the host OS and architecture, the account that will run the tool, and which outputs the user wants. Inspect existing executables, configuration and services before installing anything. Reuse the user's package manager and preserve existing settings. Perform the requested setup from the shell and let the user handle browser logins or enter secrets directly into their credential store.

1. Read one platform guide. Use [Linux](references/linux.md), [macOS](references/macos.md), or [Windows with WSL 2](references/windows.md). Follow the shared [build and update procedure](references/build.md).
2. For new transcriptions, install and authenticate the ElevenLabs CLI. Verify `yt-dlp`, `ffmpeg`, `ffprobe` and `elevenlabs speech-to-text convert --help` on the runtime PATH. An existing ASR cache can be rendered without those tools.
3. Read [optional integrations](references/integrations.md) to set up Notion, hymt or md2audio only when requested. Use [Telegram setup](references/telegram.md) when the user wants a bot. Verify the same PATH, home, credentials and config as the eventual service account.
4. Run the platform guide's checks. Report which capabilities work and the first blocker for any that remain unavailable. Use the sibling [transcript workflow](https://github.com/RyderFreeman4Logos/pod2notion/blob/main/skills/transcript-translate/SKILL.md) for an episode or an offline replay.

If the device cannot run a small translation model, first check for a supported model on another user-controlled device. If no acceptable translation backend is available, set up transcription and original Markdown output. Without Notion, show the user the completed Markdown path so they can attach it manually when discussing the episode with an agent.
