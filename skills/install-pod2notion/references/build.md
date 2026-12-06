# Build and update

Confirm that `git --version`, `rustc --version`, `cargo --version` and `cc --version` succeed. Use a current stable Rust toolchain and honor the checkout's `rust-version`. Tell a user with no existing toolchain which binaries will be installed before changing their setup.

If they use mise, install the maintained Git branch and verify the shim in the same shell:

```sh
mise use --global 'cargo:https://github.com/RyderFreeman4Logos/pod2notion@branch:main'
mise which pod2notion
pod2notion --version
```

If mise is absent, use the [official mise installation and shell activation guide](https://mise.jdx.dev/getting-started.html) or use Cargo directly. Verify a source build from a clean checkout of the selected revision:

```sh
git clone https://github.com/RyderFreeman4Logos/pod2notion.git
cd pod2notion
cargo build --locked --release
./target/release/pod2notion --version
./target/release/pod2notion render --help
```

For a first source install, run `cargo install --path . --locked --root "$HOME/.local"` and ensure `$HOME/.local/bin` is on PATH. Confirm which executable the user's shell and service will use. Default features include both Telegram transports. Use `--no-default-features` when the user only wants a CLI-only build.

For a running installation, build the candidate in a separate checkout or prefix first. Verify its commit and smoke tests before publishing it. For a standalone binary, stage a temporary sibling on the destination filesystem and rename it into place after verification. For an existing managed mise installation, prefer its updater. Treat the branch ref and Cargo receipt as the revision, since `--version` alone can stay the same. Restart a bot only when it is idle and verify the new running executable and health. Keep the previous candidate or receipt available for recovery.

For new transcriptions run `elevenlabs auth status --format json` under the runtime account. If needed, use `elevenlabs auth login` and let the user finish OAuth, or have them supply `ELEVENLABS_API_KEY` through their secret environment. `pod2notion doctor` checks dependencies and optional Notion. Review each line independently because the exit status also reflects optional capabilities. A real URL submission can incur ASR spend. Verify compilation and CLI setup with `--version`, `render --help`, and offline replay of an existing cache when available.
