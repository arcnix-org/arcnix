# 阿牛桌面（Arcnix）

[English](README.md) · [下载](https://arcnix.org/zh-cn/#downloads) · [快速上手](https://arcnix.org/zh-cn/docs/quick-start/) · [使用文档](https://arcnix.org/zh-cn/docs/)

阿牛桌面是一个通过 SSH 管理 Linux 服务器的桌面应用。界面运行在你的电脑上，终端和管理命令使用你的 SSH 账号在服务器上执行，远程文件通过 SFTP 读写。服务器开启 SSH 即可连接，无需安装阿牛桌面服务端。

## 主要功能

- **文件与代码**　在本机和服务器之间传输文件，查看图片、阅读 PDF、编辑远程文本和预览 Markdown。Windows x64 还支持播放远程 MP4 和 MKV。
- **终端**　在指定远程目录打开交互式终端，也可以在代码编辑器里使用终端。
- **监控与 Docker**　查看资源用量、服务和日志。在运行 Docker 的服务器上检查容器、端口和卷。
- **任务与备份**　在多台服务器上审核并运行脚本，查询已提交任务的结果，从 restic 快照恢复文件。

客户端提供 Windows x64、macOS Apple Silicon，以及 Linux x64 和 ARM64 下载包。
Intel Mac 用户可从通过的 [CI 运行记录](https://github.com/arcnix-org/arcnix/actions/workflows/ci.yml)下载 `arcnix-macos-amd64` 测试包。

## 体验本机桌面

点击服务器搜索框上方的「体验本机桌面」。每次进入时，可选择「只读模式」（推荐）或「读写模式」。演示使用当前 Windows、macOS 或 Linux 账号，无需配置 SSH。只读模式可以浏览真实文件、查看代码和播放支持的媒体。选择读写模式后，可以新建、重命名和保存文件，也可以在终端中运行本机命令。

Windows 终端优先使用系统自带的 Windows PowerShell，也支持安装在标准位置或加入 PATH 的 PowerShell 7。如果两者都找不到，文件管理和监控仍可使用。监控直接从 Windows 获取 CPU、内存和磁盘使用情况。

要直接打开本机 Shell，在服务器列表的「⋯」菜单中选择「新建本机终端」，再选择一个 Shell。Windows 会列出已安装的 Windows PowerShell、PowerShell 7、命令提示符和 Git Bash。macOS 和 Linux 会列出登录 Shell 以及 `/etc/shells` 中可执行的 Shell。终端在读写模式的本机桌面中打开。

点击终端标题栏的「命令」按钮，可在终端旁打开命令面板。「快捷命令」列出在「脚本」中保存的命令，并使用参数的默认值。「历史」按从新到旧列出账号的 bash、zsh 或 fish 历史命令（Windows 本机终端还包括 PowerShell 历史）。点击命令会把它输入到终端但不运行，也可以选择「在终端中运行」。快捷命令与「脚本」中一样在单独的 `sh` 中运行，因此需要 Unix shell 标签页。历史中的命令可以保存为快捷命令。打开列表时只读取每个历史文件的末尾部分，阿牛桌面不保存副本。bash 在 shell 退出时才写入历史，因此仍打开的 shell 中的命令可能不在列表中。

在 Windows 本机桌面和 Windows SSH 服务器上，可通过「终端 → 设置 → 默认配置文件」选择新标签页使用的 Shell。列表由实际运行终端的机器检测。「系统默认」沿用本机默认 Shell 或服务器的 SSH 登录 Shell。已打开或恢复的标签页保留各自的 Shell。

在主程序的全局「设置 → AI 助手」中选择服务商，所有服务器共用：Anthropic（Claude）、OpenAI、Google Gemini、DeepSeek、通义千问、月之暗面、智谱、Mistral、xAI、Groq、OpenRouter、Azure OpenAI、本机 Ollama 或任意 OpenAI 兼容接口。API 密钥保存在系统钥匙串中。在终端中按 Ctrl+Shift+I（macOS 为 ⌘I）或点击 AI 助手按钮，描述任务即可获得命令。「插入」只输入命令而不运行，你可以先检查再按回车。要解释命令、错误或输出，选中后在右键菜单中选择「用 AI 解释」。只有你在助手中输入的内容或选择解释的文本会被发送，并附带操作系统和 shell 名称；调查时还会发送所显示步骤的结果。「调查」则回答关于已连接服务器的问题，例如“nginx 为什么启动失败？”：助手会逐步读取进程列表、服务、服务状态、磁盘使用情况和最近的日志，每一步及其结果都会显示出来。它不能运行命令；需要更改时会提议一个任务，由你在常规任务对话框中审核并启动。

在本机桌面的「文件」中双击 DOCX、XLSX 或 PPTX，或从启动器打开「Office」。支持缩放、切换工作表和幻灯片。在本机「读写模式」中，DOCX 默认进入编辑器，可修改正文、设置段落样式、加粗或斜体，也可以撤销和重做。「保存」会显示当前文件路径，确认后写回。也可选择「另存 DOCX」保存副本。单个文件上限为 32 MiB，复杂版式按 Syntra 的导入能力显示。

在支持 SFTP 的 SSH 桌面中，双击远端 DOCX、XLSX 或 PPTX 即可打开本地缓存副本。每个服务器配置使用独立的缓存目录。编辑 Word 后选择「保存到服务器」，阿牛桌面会先保存本地副本，再核对远端内容和文件属性，确认版本一致才上传替换。遇到冲突或上传失败时，Office 会显示缓存路径。重启后可从 Office 的「待上传文件」找回副本并重试，即使远端原件已经删除。也可以选择「打开服务器版本」，同时保留本地副本。Excel 和 PowerPoint 文件支持阅读。

演示桌面偏好保存在 `~/.arcnix/self-demo-server/local-<os>/desktop.json`。使用自定义配置时，演示目录位于配置文件旁。首次进入时会导入原有的本机桌面偏好。

## 使用已保存的 WSL 服务器（Windows）

在服务器侧栏选中已保存的 WSL 配置，点击「连接」即可默认使用本机直连。终端通过 `wsl.exe` 启动交互式 Linux shell，文件操作使用发行版的默认 Linux 账号。直连无需安装 SSH 服务或配置密码、密钥。

在「文件」中浏览目录、新建文件和文件夹、预览 UTF-8 文本，或在 Windows 与 WSL 之间上传和下载单个文件。同名目标会保留原文件。也可以从当前目录打开终端或 Windows 文件资源管理器。

若需要通过 SSH 使用完整服务器桌面，在编辑配置时选择 **SSH**，填写可从 Windows 回环地址访问的端口和认证信息。该模式需要发行版运行 OpenSSH Server，阿牛桌面会在认证前核对发行版的主机公钥。

## 功能演示

### SFTP 文件传输

上传本地文件，在传输队列中暂停和恢复上传，再从服务器下载文件。

![阿牛桌面并排显示本地和远程目录，传输队列显示上传与下载进度。](docs/media/file-transfer.gif)

### 远程代码编辑

编辑并保存服务器上的 Markdown 文件，在源码右侧查看渲染效果。

![阿牛桌面在代码编辑器中打开 handover.md，保存修改并在分栏中显示 Markdown 预览。](docs/media/remote-editing.gif)

### 服务器监控

查看网络吞吐量，再切换到服务页面读取 Nginx 日志。

在 Linux 服务器上，点击“进程”中某个进程的详情按钮，可以查看它的用户、启动时间、完整命令行和工作目录，并结束进程（SIGTERM）、强制结束（SIGKILL）或以管理员身份结束。发送信号前，阿牛桌面会确认该 PID 仍属于同一个进程。系统进程、阿牛桌面自身的连接和你这个账户的终端登录不会被结束；请改为结束其中运行的程序。此功能需要服务器上有 Python 3.9 或更高版本。

![阿牛桌面的监控窗口从网络接口统计切换到 nginx.service 的日志。](docs/media/server-monitoring.gif)

### Docker

启动已停止的容器，查看容器日志、卷挂载和端口映射。

![阿牛桌面启动 report-worker 容器并查看它的日志，然后切换到卷和端口页面。](docs/media/docker.gif)

[开发说明](docs/zh-cn/development.md) · [更新记录](CHANGELOG.md) · [Apache-2.0 许可证](LICENSE)
