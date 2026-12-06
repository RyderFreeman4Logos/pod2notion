# macOS

Use the native terminal architecture. `uname -m` should normally report `arm64` on Apple Silicon and `x86_64` on Intel. If Xcode command-line tools are missing, run `xcode-select --install` and wait for the system dialog to complete before building.

With Homebrew available:

```sh
brew install git ffmpeg yt-dlp
brew install elevenlabs/tap/elevenlabs
```

ElevenLabs is only needed for a fresh online transcription. Install a current stable Rust toolchain through [rustup](https://rustup.rs/) or reuse the user's healthy Cargo installation. Switch to the native Homebrew environment if the current shell mixes Intel and ARM tools. Follow [build and update](build.md) and perform a native build and smoke test before reporting macOS support on this device. For Telegram at login use a user LaunchAgent and put the actual tool directories on its PATH. See [Telegram setup](telegram.md).
