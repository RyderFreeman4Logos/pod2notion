# Linux

Check architecture with `uname -m`. This package targets Linux x86-64 or ARM64 with a C toolchain. Use the native package manager for build and media tools. For current Debian or Ubuntu:

```sh
sudo apt-get update
sudo apt-get install build-essential git curl ca-certificates ffmpeg
```

On Fedora, install `gcc`, `git`, `curl` and the distro's `ffmpeg-free` package. If the required audio encoder is missing, use an FFmpeg build with that encoder. On Arch Linux use `base-devel git curl ffmpeg`. Verify `ffmpeg -encoders` if building or sending audio. Install or update yt-dlp using the [upstream installation guide](https://github.com/yt-dlp/yt-dlp/wiki/Installation) and verify that the chosen download method supports the current platform and its JavaScript requirements. Old distribution builds can stop working with YouTube.

Install current stable Rust using [rustup](https://rustup.rs/) if Cargo is missing or too old. Load the Cargo environment in this shell with `. "$HOME/.cargo/env"` when using the standard rustup installation. Follow [build and update](build.md). To install ElevenLabs for fresh transcriptions, use `npm install -g @elevenlabs/cli` with a current user-managed Node.js installation or the [official Linux installer](https://github.com/elevenlabs/cli#installation).
