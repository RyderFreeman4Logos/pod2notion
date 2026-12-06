# Windows with WSL 2

Run pod2notion in WSL 2. Its current Rust source uses Unix filesystem and process APIs. The Windows build of an individual external CLI does not make that CLI available to a Linux pod2notion process.

From PowerShell inspect `wsl --list --verbose`. If no WSL 2 distro is available, use the [Microsoft WSL installation guide](https://learn.microsoft.com/windows/wsl/install). For example, `wsl --install -d Ubuntu` may require Windows elevation and a reboot. Continue inside Ubuntu after its first-time setup.

Read [Linux](linux.md) for the packages and build. Keep the checkout, cache, binaries and secrets under the WSL user's Linux home. Install yt-dlp, FFmpeg and optional programs inside the distro. If the user wants automatic operation, see [WSL systemd support](https://learn.microsoft.com/windows/wsl/systemd) and [Telegram setup](telegram.md). A unit enabled in WSL starts when the distro starts. Check the Windows-side startup and WSL instance lifetime separately for unattended operation.
