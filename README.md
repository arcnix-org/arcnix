<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="crates/arcnix/assets/arcnix-dark.svg">
    <img src="crates/arcnix/assets/arcnix-light.svg" width="128" height="128" alt="Arcnix bull head logo">
  </picture>
</p>

<h1 align="center">Arcnix</h1>

<p align="center">
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="https://arcnix.org/#downloads">Download</a> ·
  <a href="https://arcnix.org/docs/quick-start/">Quick start</a> ·
  <a href="https://arcnix.org/docs/">Documentation</a>
</p>

<p align="center"><strong>An agentless desktop app for managing Linux servers over SSH.</strong></p>

Arcnix runs the entire management interface on your computer and operates servers strictly over your existing SSH and SFTP connections. Your server only needs standard SSH—**no server-side agent, no web panel, and no extra open ports**.

## Why client-side instead of a server panel?

Traditional server management software (web panels and agent-based dashboards) installs a resident service on your server and opens another listening port. Arcnix takes a clean client-side approach:

- **No extra attack surface** — Traditional panels expose an extra port and web login that scanners and attackers constantly target. Arcnix leaves nothing listening on the server; everything runs over SSH.
- **No conflicts with existing web services** — Because Arcnix never installs its own web server, reverse proxy, or runtime on the host, it won't occupy ports 80/443 or conflict with Nginx, Caddy, Docker, or production apps already deployed there.
- **Reuses your SSH security model** — Connect using your existing OpenSSH config, keys, or passwords (saved in your OS keychain), with host-key verification and privileges scoped to your SSH account and explicit `sudo`.
- **Zero idle overhead** — No background daemon stays on the server consuming CPU or memory when you close the app.

| | Arcnix (Client-side Desktop) | Traditional Server Panels |
|---|---|---|
| **Server installation** | None (uses existing SSH/SFTP) | Requires installing an agent or panel service |
| **Attack surface** | No new ports or web endpoints | Opens extra panel ports and web login UI |
| **Service conflicts** | Untouched ports, proxies, and runtime | Can clash with Nginx, Caddy, ports, or packages |
| **Access control** | Your SSH account + explicit `sudo` | Separate panel auth, often backed by root daemons |
| **Idle server cost** | Zero when disconnected | Resident process runs 24/7 |

## What you can do

- **Files, editor & media** — Dual-pane SFTP transfers with pause/resume, remote archive tools, code editor with Markdown preview, PDF/image/Office viewing, and remote video playback.
- **Terminal & port forwarding** — Multi-tab SSH terminals with quick commands, shell history, local/remote/SOCKS5 tunnels, and optional AI command help & read-only server diagnostics.
- **Code Editor** — Open a folder, search across files (Ctrl+Shift+F), preview replacements (Ctrl+Shift+H) and review Git changes (Ctrl+Shift+G). Choose a theme in editor settings. In both the integrated and standalone terminal, press Right to accept a suggestion. Turn off Command suggestions in Terminal settings to clear per-tab suggestion history.
- **Copilot (Apple silicon Macs)** — Ask about a server or your Mac. It is read-only, and asks before it sends a file, log or terminal output to your AI provider. [How it works](docs/en/copilot.md).
- **Monitoring & logs** — Live CPU, memory, disk, network, and process inspection, plus systemd service control and `journalctl` / log viewing.
- **Containers, web & security** — Manage Docker & Compose, Nginx, Caddy, UFW firewall, Fail2ban, Redis, PostgreSQL, and APT system updates.
- **Automation & backups** — Run scripts across hosts, manage cron / systemd timers, compare configs, and restore files from restic snapshots.
- **Local desktop & WSL** — Built-in local desktop mode (with read-only/read-write demo) and direct WSL access on Windows without SSH.

## Downloads

Desktop packages are available for **Windows (x64)**, **macOS (Apple Silicon & Intel)**, and **Linux (x64 & ARM64)** on [arcnix.org](https://arcnix.org/#downloads) and [GitHub Releases](https://github.com/arcnix-org/arcnix/releases).

## Feature demos

### SFTP file transfer

![Arcnix shows local and remote folders side by side with upload and download progress in the transfer queue.](docs/media/file-transfer.gif)

### Remote code editing

![Arcnix opens handover.md in the code editor and renders the saved changes in a split Markdown preview.](docs/media/remote-editing.gif)

### Server monitoring

![Arcnix Monitor switches from network interface statistics to the logs for nginx.service.](docs/media/server-monitoring.gif)

### Docker

![Arcnix starts report-worker, reads its logs, then switches to the Volumes and Ports views.](docs/media/docker.gif)

---

[Development](docs/en/development.md) · [Changelog](CHANGELOG.md) · [Apache-2.0 license](LICENSE)
