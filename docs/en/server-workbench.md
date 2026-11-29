# Server Management Workbench

Arcnix is positioned as a desktop application that drives common server management operations over SSH. File transfer is one module; software management, resource monitoring, services, and logs should each have their own clear workspace, rather than crowding all features into the file toolbar.

## Implemented: System Software

- Automatically detects the Linux distribution, APT / DNF / YUM / APK / Pacman, and root and sudo availability.
- Debian / Ubuntu APT is currently fully implemented: search, view installed packages and versions, install simulation preview, confirm install, and update the package source index.
- Software management only requires SSH; the SFTP subsystem may be absent without affecting command execution and software management.
- The UI does not send arbitrary commands: the backend generates a typed plan bound to the session and the preview request identifier; confirmation can consume a plan in the same session only once, and plans become invalid after switching servers.
- Input is strictly validated and quoted; exact package names are verified through apt-cache metadata, avoiding apt's legacy regex fallback. Install simulation rejects Remv, and execution continues to use --no-remove.
- The sudo password is passed only via stdin; displayed commands and plans contain no secrets. Output is filtered by byte stream for verbatim credentials, covering chunk and UTF-8 boundaries. The client does not persist this password.
- On servers that support background tasks, software changes are executed through systemd, and Arcnix saves the log and exit result. When background tasks are unavailable, the App Center can fill the system package or Snap command into a new terminal; the user checks it and presses Enter to run it, then refreshes the inventory manually after completion. Browsing directories and querying software sources use the current account.
- Submission uses a separate connection; an accepted task does not depend on the current workspace or on the client staying open. After disconnecting, switching servers, or closing the client, reconnect to query the original task; if the submission confirmation is lost it stays unknown and is not automatically re-executed. Installation status, service checks, and application health are verified separately.

Updating the package source index and upgrading installed packages are two different operations. Installation keeps existing packages by default; after explicitly choosing to upgrade/configure existing packages, a pre-check is re-run and item-by-item changes are reviewed. There is currently no uninstall, unattended full-system upgrade, or full system rollback promise.

## Implemented: Resource Overview and System Logs

The resource module reads Linux `/proc/stat`, `meminfo`, `loadavg`, `uptime`, `net/dev`, and `df -Pk`, uses typed snapshots, and keeps an unavailable state for missing metrics. CPU usage and network rates are computed from consecutive snapshots on the same connection; the first snapshot waits for the next sample, and no simulated values are filled in. Besides values and tables, CPU, memory, and network trends during the connection can be viewed over 1 / 5 / 15 minutes, with mouse and keyboard support for inspecting samples, pausing, and clearing history. The timeline uses the client's monotonic clock and rates use server counters; missing data, failures, pauses, page switches, and restarts are not zero-filled or connected across segments. History is at most 15 minutes and 1,024 reads, exists only in memory for the current connection, and is cleared when the connection changes or the client closes.

The log module reads journalctl JSON snapshots and supports queries by time range, service unit, and level; it can also view traditional log files within a fixed allowlist that the current account can read. Query parameters are validated and then used to generate read-only commands, with no arbitrary path or shell input and no automatic sudo. The number of log entries and response size are limited, multi-line messages are displayed as text, and errors and permission hints are kept.

Both modules auto-refresh only on the current page, with at most one pending request per module. SSH remains a serial work channel; when file transfers or system tasks occupy the connection, sampling may be delayed, and timed requests do not accumulate. Switching connections clears old data, and stale responses are rejected by connection generation and request identifier.

References: [Linux proc](https://www.kernel.org/doc/html/latest/filesystems/proc.html), [journalctl](https://www.freedesktop.org/software/systemd/man/latest/journalctl.html).

## Services, Commands, and Global Entries

The services page has implemented the loaded systemd service list, filtering, status, and corresponding logs; start/stop/restart preselect the current server, and targets can also be added in the unified task form. Custom multi-line commands can be saved and then used on different servers, while interactive programs are still run by the terminal.

On the left, Servers is the first entry; scripts, tasks, backups, diagnostics, and configuration are global capabilities; files, software, services, resources, and system logs stay in the server workspace. The configuration center additionally provides current-file comparison across multiple servers without needing to switch the connected workspace. Long operations are executed by the server, on-demand queries can end when the client closes, and no client-resident scheduling is added.

## Later Modules

1. Resource adaptation: the existing during-connection curves already support Linux; other remote systems and additional metrics need separate adaptation. No offline collection or resident monitoring is added.
2. Other package manager adaptation: DNF / YUM, APK, Pacman; execution is opened only after querying, preview, and permission models are verified in their respective real environments.
3. Other common maintenance tasks: provide preview, permissions, task logs, and results through independent operation adapters, with the verification scope made explicit item by item.

These later capabilities are not shown in the current product as simulated charts or unavailable buttons.

## Command References

Current APT operations are based on the official manuals:

- [Debian apt-get](https://manpages.debian.org/testing/apt/apt-get.8.en.html): simulated runs, install, update index, and --no-remove.
- [Debian apt-cache](https://manpages.debian.org/testing/apt/apt-cache.8.en.html): package search and metadata queries.
- [Debian dpkg-query](https://manpages.debian.org/testing/dpkg/dpkg-query.1.en.html): installed package status, version, and structured fields.
- [Sudo manual](https://www.sudo.ws/docs/man/sudo.man/): non-interactive and stdin password options.

## Verification Boundaries

Current stage-by-stage tests, desktop acceptance, real Linux / OpenSSH acceptance, and the uncovered matrix are in the [validation record](validation.md). Fixed responses or synthetic SSH do not represent all distributions, authentication methods, and real package management environments; real environments and versions that have passed are listed separately in the corresponding acceptance sections.
