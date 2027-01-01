<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="crates/arcnix/assets/arcnix-dark.svg">
    <img src="crates/arcnix/assets/arcnix-light.svg" width="128" height="128" alt="阿牛桌面牛头标志">
  </picture>
</p>

<h1 align="center">阿牛桌面（Arcnix）</h1>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="https://arcnix.org/zh-cn/#downloads">下载</a> ·
  <a href="https://arcnix.org/zh-cn/docs/quick-start/">快速上手</a> ·
  <a href="https://arcnix.org/zh-cn/docs/">使用文档</a>
</p>

<p align="center"><strong>无需安装服务端的 SSH 桌面服务器管理工具。</strong></p>

阿牛桌面将所有管理界面和逻辑运行在你自己的电脑上，完全通过现有的 SSH / SFTP 连接操作 Linux 服务器。服务器只要开启标准 SSH 即可使用——**不装 Agent、不搭 Web 面板、不额外开放端口**。

## 与传统服务器端管理面板的区别

传统的服务器管理软件（各类 Web 面板、运维 Agent 等）需要在服务器上安装常驻服务并开放管理端口。阿牛桌面采用纯客户端架构，从根本上避免这些问题：

- **不会多出一个被黑客攻击的面** — 传统面板会在服务器上新增监听端口和 Web 登录入口，成为扫描器与漏洞利用的重点目标；阿牛桌面不在服务器监听任何新端口，一切操作均走 SSH 通道。
- **不与服务器现有 Web 服务冲突** — 不在服务器上安装自己的 Web 服务器、反向代理或运行时，不会占用 80/443 等端口，也不会干扰服务器上已部署的 Nginx、Caddy、Docker 或业务应用。
- **沿用现有 SSH 安全模型** — 直接使用本机 OpenSSH 配置、私钥或密码（凭据保存在系统钥匙串中），通过 SSH 主机公钥校验，权限严格受限于你的 SSH 账号与显式 `sudo`。
- **零常驻资源开销** — 断开连接即彻底退出，不会在服务器上留下 24 小时占用 CPU 和内存的后台守护进程。

| | 阿牛桌面（Arcnix 客户端） | 传统服务器端管理面板 |
|---|---|---|
| **服务端部署** | 无需安装（直接复用 SSH / SFTP） | 需在服务器安装面板或 Agent 服务 |
| **安全攻击面** | 不新增端口与 Web 入口 | 多出管理端口与面板登录暴露面 |
| **环境与端口冲突** | 不改动现有端口、反代与运行时 | 易与现有 Nginx、Caddy、端口或依赖冲突 |
| **权限与认证** | 沿用 SSH 账号 + 显式 `sudo` | 独立面板账号体系，常以高权限守护进程运行 |
| **闲置资源占用** | 断开即零占用 | 后台服务全天常驻耗费资源 |

## 核心功能

- **文件、编辑与媒体** — 双栏 SFTP 传输（支持暂停/续传）、远程压缩解压、代码编辑与 Markdown 实时预览、PDF/图片/Office 查阅以及远程视频播放。
- **终端与端口转发** — 多标签 SSH 终端，支持快捷命令、历史记录、本地/远程/SOCKS5 端口转发，并可选配 AI 命令辅助与只读故障排查。
- **代码编辑器** — 打开文件夹后，按 Ctrl+Shift+F 跨文件搜索，按 Ctrl+Shift+H 预览替换，按 Ctrl+Shift+G 查看 Git 更改。可在编辑器设置中换肤。底部终端和独立终端都支持按右方向键采纳建议，在终端设置中关闭命令建议会清空各标签页的建议历史。
- **Copilot（Apple 芯片 Mac）** — 就服务器或这台 Mac 提问。它是只读的，将文件、日志或终端输出发送给 AI 服务商之前会先询问。[工作方式](docs/zh-cn/copilot.md)。
- **监控与日志** — 实时查看 CPU、内存、磁盘、网络与进程详情，管理 systemd 服务并检索 `journalctl` 及系统日志。
- **容器、Web 与安全** — 可视化管理 Docker / Compose、Nginx、Caddy、UFW 防火墙、Fail2ban、Redis、PostgreSQL 与 APT 系统更新。
- **自动化与备份** — 跨主机执行脚本、管理 cron 与 systemd 定时器、对比多机配置，以及从 restic 快照恢复文件。
- **本机桌面与 WSL** — 内置本机桌面体验（支持只读/读写模式），Windows 下可直接管理 WSL 发行版而无需配置 SSH。

## 下载安装

提供 **Windows (x64)**、**macOS (Apple Silicon / Intel)** 与 **Linux (x64 / ARM64)** 安装包，可前往[官网下载页](https://arcnix.org/zh-cn/#downloads)或 [GitHub Releases](https://github.com/arcnix-org/arcnix/releases) 获取。

## 功能演示

### SFTP 文件传输

![阿牛桌面并排显示本地和远程目录，传输队列显示上传与下载进度。](docs/media/file-transfer.gif)

### 远程代码编辑

![阿牛桌面在代码编辑器中打开 handover.md，保存修改并在分栏中显示 Markdown 预览。](docs/media/remote-editing.gif)

### 服务器监控

![阿牛桌面的监控窗口从网络接口统计切换到 nginx.service 的日志。](docs/media/server-monitoring.gif)

### Docker

![阿牛桌面启动 report-worker 容器并查看它的日志，然后切换到卷和端口页面。](docs/media/docker.gif)

---

[开发说明](docs/zh-cn/development.md) · [更新记录](CHANGELOG.md) · [Apache-2.0 许可证](LICENSE)
