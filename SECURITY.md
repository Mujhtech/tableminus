# Security policy

## Reporting a vulnerability

Please don't open a public issue for a security problem. Report it privately
on GitHub: the repository's **Security** tab, then **Report a vulnerability**
([direct link](https://github.com/Mujhtech/tableminus/security/advisories/new)).

Say what is affected (the version or commit, the operating system, the
database engine), how to reproduce it, and what an attacker gains. A proof of
concept helps.

The reply comes in that private advisory. Once a fix is released, the
advisory is published, crediting you unless you'd rather not be named.

## Supported versions

Fixes go into `main` and the next release. Only the latest release is
supported.

## What counts

TableMinus holds database credentials and can run SQL against production
servers, so these are in scope:

- **Credentials.** Database and SSH passwords and AI keys are kept in the
  system keychain. A way for them to leave it, or to show up in logs, the
  console, exported connections, crash output or files on disk, is a
  vulnerability. (The agent token is kept in the settings file by design:
  agents keep it in their own settings files in the clear.)
- **The agent server (MCP).** It is off until turned on in Preferences →
  Agents, and listens on 127.0.0.1 only, checking the `Host` and `Origin`
  headers so web pages can't reach it. Other machines reach it only over a
  Tailscale tailnet, when that is turned on. Getting past those checks, the
  optional token, or the approval of data changes (connections tagged
  Production always ask) is in scope. So is feedback an agent drafts
  (send_feedback) reaching GitHub without the user opening and submitting
  it, or carrying more of a connection than its engine.
- **Safe mode.** Running a write on a read-only or confirm-first connection
  without the confirmation it asks for.
- **Untrusted files and data.** Connection imports, `.sql` files, CSV and JSON
  imports, theme files, or what a server sends back, made to run commands,
  write files outside where they should, or crash the app in an exploitable
  way.
- **SSH tunnels.** Anything that weakens the checks of the system's `ssh`
  that tunnels run through, or exposes a password given for one.
- **The AI assistant.** Table rows sent to an AI provider: the assistant is
  meant to see the schema, never the data.

Out of scope:

- Problems in the database servers, cloud services or AI providers
  themselves.
- Attacks that need code already running as your user on your computer.
- Statements a database user is allowed to run: TableMinus runs what you,
  or an agent you allowed, sends.
