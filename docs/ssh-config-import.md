# OpenSSH Site Import

Core API: `ssh_config::import_file(&Path) -> Result<ImportReport>` and `parse_config(&str) -> Result<ImportReport>`. The report contains `servers: Vec<ServerProfile>` and `warnings: Vec<String>`. It does not save configuration automatically, make network connections, or execute commands from the configuration.

Explicit `Host` aliases, multiple aliases, wildcard default blocks, and `!` exclusion patterns are supported; host matching is ASCII case-insensitive. The first matching value is applied in file order, for `HostName`, `User`, `Port`, and `IdentityFile`. A wildcard by itself does not produce a site, and duplicate aliases are imported only once. When User is missing, the current local username is used; the default port is 22 and the default remote path is `.`.

Quotes, comments, and `Key=value` are supported, and backslashes in ordinary Windows paths are preserved. IdentityFile can expand the current user's `~`, `%d`, `%h`, `%n`, `%r`, `%p`, and `%%`; environment variables are not expanded and commands are not executed. When there are multiple IdentityFile entries, only the first is chosen; later ones can be changed in the server editor. Only the path of a key file is recorded; the file is not opened during import.

A file containing Include or Match is skipped as a whole with a warning, so that jump hosts or conditional rules are not missed. A validly matching ProxyJump, ProxyCommand, CertificateFile, IdentityAgent, RemoteCommand, or LocalCommand (other than none) causes the corresponding site to be skipped; Arcnix never bypasses the proxy to connect directly. Other options are not imported and are listed in the report; connections use Arcnix's own settings and fingerprint trust mechanism. Import cannot fully replace all of OpenSSH's configuration behavior.

Files are limited to UTF-8, 1 MiB, 512 explicit aliases, and 8192 options. Invalid sites are skipped individually with the reason reported; broken syntax returns an error. The password / private key passphrase of imported sites is empty; secrets cannot be recovered from the configuration.
