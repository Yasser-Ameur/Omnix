# Security policy

## Reporting a vulnerability

Report a vulnerability privately through GitHub. Open the repository's **Security** tab, choose **Report a vulnerability**, and describe what you found. Please do not open a public issue or pull request for it.

A useful report names the version or commit, the platform, the steps to reproduce, and what an attacker gains.

## What is in scope

- **Provider key handling.** How Omnix stores, resolves, masks and logs API keys, and anything that writes a key to a log, a transcript or a request record.
- **The local server.** `omnix serve` listens on the loopback interface behind a per boot token, and has an opt in remote control listener. Bypassing the token, the pairing flow or the scopes is in scope.
- **The pty and the sandbox.** The terminal sessions the server opens, and the OS sandbox around `run_command` and `apply_patch` on Windows, Linux and macOS. A write outside the allowed folders, or a confined command reaching the server, is in scope.
- **Mods and plugins loading code.** Mods run JavaScript inside the server and plugins are compiled into the binary. A mod or plugin that escapes its documented reach, or code that loads without the trust step a project requires, is in scope.

A problem in a vendor CLI that Omnix runs (`claude`, `codex`), or in a model provider's service, belongs to that vendor.

## Supported versions

Only the latest release is supported. Until binaries are published, only the `main` branch is supported.
