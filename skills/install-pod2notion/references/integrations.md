# Optional integrations

## Notion

Use the vendor's [Notion CLI skill](https://github.com/makenotion/skills/tree/main/skills/notion-cli) and [installation guide](https://www.notion.com/help/use-notion-from-your-terminal-with-notion-cli). If the runtime account has no supported CLI and the user uses npm, `npm install -g ntn` installs the official CLI. Reuse a working `nln` or `ntn`. If login is needed, launch `ntn login` and let the user complete the login and choose the workspace. Check the identity using the runtime account. Set `notion_cli` to the compatible CLI pod2notion will select, which checks `nln` before `ntn`.

```sh
notion_cli=ntn  # use nln when it is the selected compatible CLI
"$notion_cli" api v1/users/me -X GET >/dev/null
```

Use the account and credential storage available to the runtime service. Check access to the private parent the user wants. Use `--parent page:UUID` or `--parent data-source:UUID` when provided. A connection that supports private workspace-level page creation can use the CLI's default destination. Use `--no-notion` to keep the export local when the user opts out. If they want to discuss it with an agent on a different machine, show them which Markdown to attach.

## Translation and speech

- Set up the model endpoint and CLI with [install-hymt](https://github.com/RyderFreeman4Logos/hymt/tree/main/skills/install-hymt). Hy-MT3 has an official quantized 1.8B model. Verify that it actually loads and translates on the device before enabling it. An existing user-controlled endpoint can also be used. Validate a short English-to-Chinese and Chinese-to-English sample using the same CLI and machine the pipeline will use.
- Set up optional speech with the md2audio skill. Keep free Microsoft Edge preset voices as the default. Edge sends the speech text to Microsoft's service. As of December 2026, we lack reliable evidence that another service consistently reads long-form Mandarin more faithfully. Edge can still read words incorrectly, skip them, or repeat them. Set up a local or voice-cloning backend only on explicit request. [md2audio installation](https://github.com/RyderFreeman4Logos/md2audio/tree/main/skills/install-md2audio), [fidelity evidence](https://github.com/RyderFreeman4Logos/md2audio/issues/30)
- When model inference is unavailable, run the original-language transcript workflow without `--translate` or `--audio`. When only TTS is unavailable, translation still works without `--audio`. Podcast delivery through the Telegram worker expects translation and speech. Use the CLI for a transcript-only workflow.
