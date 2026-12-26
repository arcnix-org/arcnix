# Copilot

Copilot answers questions about a server, or about your Mac, and can look things up to do it. It is read-only: it changes no file, runs no command and starts no task. A command it suggests is text for you to copy.

**Available on Macs with Apple silicon.** Arcnix for Intel Macs, Windows and Linux does not include it. The terminal assistant still offers Ask and Explain on every platform. Investigate has been removed.

## Set it up

1. In **Settings → Copilot**, choose DeepSeek, OpenAI, Anthropic or Gemini, and save your API key. A key you already saved for Ask or Explain is used as it is.
2. Connect to a server whose host key you trust, or open this Mac's desktop, and open the Copilot panel.
3. Download the runtime when the panel offers it (53 MB). Arcnix checks it before installing it.

Your provider bills you for what Copilot sends. Arcnix cannot set a spending limit. Before this release, only DeepSeek was tested with a real account; the other three were tested with simulated providers.

## What it reads, and when it asks

| What | On a server | On this Mac |
| --- | --- | --- |
| Disks, and the kind of window in front | Sent without asking | Sent without asking |
| Services | Sent without asking | Not available |
| Processes | Sent without asking | Asks each time |
| Folders, files, logs and terminal output | Asks each time | Asks each time |

- **You see exactly what would be sent.** Arcnix reads it first, hides the secrets it recognizes and shows you the result. Nothing of it goes to the provider unless you press **Allow**, for that one time.
- **Hiding secrets is a help, not a guarantee.** Read the card before you allow it. In what is sent without asking, Arcnix replaces the account names and paths it recognizes, but the name of a process or service can still contain one.
- **Some files are never read:** SSH keys, keychains, common credential files and Arcnix's own data. On this Mac that includes browser profiles, mail and messages.
- **macOS may ask too,** the first time Arcnix opens something in Documents, Desktop or Downloads.

Conversations belong to one server and account, or to this Mac, and are never mixed. A changed host key or address starts new ones.

## Switching providers

Switching providers starts a new conversation. You can still read older conversations in History. If you choose **Continue with this provider** on an older conversation, your next message sends its entire history to the new provider, including earlier tool results and summaries. Choose **New conversation** to keep that history separate.

## What it keeps

Conversations, and the results you allowed, stay on this Mac until you use **Settings → Copilot → Delete all copilot data**. That deletes them for all servers and keeps the runtime, your settings and your API key. A single conversation cannot be deleted. What was sent to your provider is subject to its terms.

Your API key is in the macOS keychain. The runtime never gets it: Arcnix adds it to each request, and answers only the runtime it started.

## Limits to know about

- The runtime is a separate program that runs with your account's rights. macOS does not confine it any further. Arcnix gives it no tools except its own, listed above.
- It can leave one socket file in your temporary folder. Deleting all copilot data removes it.
- Only one Arcnix window can use Copilot at a time.
- Only text files of at most 4 MiB are read. Logs of a single service can be read on Linux servers only.

## After an update

macOS may ask whether Arcnix may use your saved passwords and keys, because Arcnix is not signed with an Apple developer certificate and each version looks like a new program. **Always Allow** should keep it from asking again for that version.

If deletion stops because a folder is linked or contains an unexpected item, quit Arcnix and check the location of `apps/octos` and its contents before trying again. Keep unrelated files outside that folder.
