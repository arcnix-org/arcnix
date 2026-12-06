# Arcnix

[简体中文](README.zh-CN.md) · [Download](https://arcnix.org/#downloads) · [Quick start](https://arcnix.org/docs/quick-start/) · [Documentation](https://arcnix.org/docs/)

Arcnix is a desktop app for managing Linux servers over SSH. The interface runs on your computer. Arcnix uses your SSH account to open shells and run server commands, and SFTP to read and write remote files. The server needs an SSH service. It does not need an Arcnix agent.

## What you can do

- **Files and code.** Transfer files between your computer and the server, view images and PDFs, edit remote text and preview Markdown. On Windows x64, stream remote MP4 and MKV files.
- **Terminal.** Open an interactive shell in a remote folder or use the terminal inside the editor.
- **Monitoring and Docker.** Check resource usage, services and logs. Inspect containers, ports and volumes on Docker hosts.
- **Tasks and backups.** Review scripts across hosts, check the results of server-owned tasks and restore files from restic snapshots.

Desktop downloads are available for Windows x64, macOS on Apple Silicon, and Linux x64 and ARM64.
For Intel Macs, download the `arcnix-macos-amd64` artifact from a successful [CI run](https://github.com/arcnix-org/arcnix/actions/workflows/ci.yml).

## Try the local desktop

Choose **Try the local desktop** above the server search field. Each visit lets you choose **Read-only mode** (recommended) or **Read-write mode**. The demo uses your current account on Windows, macOS or Linux and requires no SSH service. Read-only mode lets you browse real files, view code and play supported media. Choose read-write mode to create, rename and save files or run terminal commands on your computer.

On Windows, Terminal uses the built-in Windows PowerShell first and can use PowerShell 7 in its standard location or on PATH if needed. If neither is available, Files and Monitor still work. Monitor reads CPU, memory and disk usage directly from Windows.

To open a shell on this computer directly, choose **New local terminal** in the server list’s **⋯** menu and pick a shell. Windows lists installed Windows PowerShell, PowerShell 7, Command Prompt and Git Bash. macOS and Linux list the login shell and executable shells from `/etc/shells`. The terminal opens in the read-write local desktop.

The **Commands** button in the terminal header opens a panel beside the terminal. **Quick commands** lists the commands saved in Scripts, with their default parameter values. **History** lists recent commands from the account’s bash, zsh or fish history (and PowerShell history for local Windows terminals), newest first. Click a command to type it into the terminal without running it, or use **Run in terminal**. A quick command runs in its own `sh`, as in Scripts, so it needs a Unix shell tab. A history entry can be saved as a quick command. Only the end of each history file is read, when you open the list, and Arcnix doesn’t keep a copy. bash writes its history when a shell exits, so commands from open shells may be missing.

On the local Windows desktop and Windows SSH servers, open **Terminal → Settings → Default profile** to choose the shell for new tabs. The list comes from the machine that runs the terminal. **System default** uses the existing local default or the server’s SSH login shell. A running or restored tab keeps its own shell.

Open the main application’s global **Settings → AI assistant** to choose a provider shared by all servers: Anthropic (Claude), OpenAI, Google Gemini, DeepSeek, Qwen, Moonshot, Zhipu, Mistral, xAI, Groq, OpenRouter, Azure OpenAI, a local Ollama or any OpenAI-compatible endpoint. The API key is kept in the system keychain. In the terminal, press Ctrl+Shift+I (⌘I on macOS) or the AI assistant button and describe a task to get a command. **Insert** types it without running it, so you can check it before pressing Enter. To explain a command, an error or some output, select it and choose **Explain with AI** from the context menu. Only what you type in the assistant or choose to explain is sent, with the operating system and shell names; when investigating, the results of the steps shown are sent too. **Investigate** answers a question about the connected server instead, such as “why is nginx failing?”: the assistant reads the process list, services, a service's status, disk usage and recent logs, one step at a time, and each step and its result is shown. It can't run commands. When a change is needed it proposes a task, which you review and start in the usual task dialog.

In the local desktop, double-click a DOCX, XLSX or PPTX file in Files, or launch **Office**. The reader supports worksheet and slide navigation and zoom. In the read-write local desktop, DOCX files open for editing. You can change text and paragraph styles, apply bold and italic formatting, and undo or redo edits. **Save** shows the current path for confirmation. Choose **Save as DOCX** to write a separate copy. Files up to 32 MiB are supported. Layout fidelity depends on Syntra’s Office importer.

On an SSH desktop with SFTP, double-click a DOCX, XLSX or PPTX in Files to open a local working copy. Each server profile has a separate cache. For Word files, **Save to server** first saves the DOCX locally, then checks the remote file’s contents and metadata before replacing it. If the upload fails or the remote file changed, Office shows the cached file’s location. Choose **Pending uploads** in Office to recover the working copy after a restart, even if the remote file was deleted. Retry the upload, or choose **Open server version** to read the current remote file and keep the local copy. Excel and PowerPoint files open for reading.

Demo desktop preferences are stored in `~/.arcnix/self-demo-server/local-<os>/desktop.json`. A custom configuration keeps the demo directory beside the configuration file. Existing local desktop preferences are imported on first use.

## Previously saved WSL servers on Windows

For a saved WSL profile, select it in **Servers** and click **Connect**. The default connection uses the distribution directly. Arcnix opens an interactive Linux shell through `wsl.exe` and runs file operations as the distribution’s default Linux user. No SSH server, password or keys are required.

Browse directories, create files and folders, preview UTF-8 text, and upload or download individual files. Copies preserve existing destinations. You can also open the current directory in a terminal or Windows File Explorer.

To use the full SSH server desktop, edit the profile, select **SSH**, and enter the port and credentials. This mode requires OpenSSH Server on a port reachable from Windows over loopback. Arcnix verifies the distribution’s SSH host public keys before authentication.

## Feature demos

### SFTP file transfer

Upload a local file, pause and resume the transfer, then download a file from the server.

![Arcnix shows local and remote folders side by side with upload and download progress in the transfer queue.](docs/media/file-transfer.gif)

### Remote code editing

Edit a Markdown file on the server, save it and open the preview beside the source.

![Arcnix opens handover.md in the code editor and renders the saved changes in a split Markdown preview.](docs/media/remote-editing.gif)

### Server monitoring

Check network throughput, then open the Services tab to read Nginx logs.

On Linux servers, the details button on a process in Processes shows its user, start time, full command line and working folder. From there you can end the process (SIGTERM), force end it (SIGKILL) or end it as administrator. Before signalling, Arcnix checks that the PID still belongs to the same process. It won't end the system, its own connection, or a terminal login of your account; end the programs running in it instead. This needs Python 3.9 or newer on the server.

![Arcnix Monitor switches from network interface statistics to the logs for nginx.service.](docs/media/server-monitoring.gif)

### Docker

Start a stopped container and inspect its logs, volume mounts and port mappings.

![Arcnix starts report-worker, reads its logs, then switches to the Volumes and Ports views.](docs/media/docker.gif)

[Development](docs/development.md) · [Changelog](CHANGELOG.md) · [Apache-2.0 license](LICENSE)
