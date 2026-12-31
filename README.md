# Agent Quota HUD

[简体中文](README.zh-CN.md) · Windows 10/11 x64 · [MIT](LICENSE)

A small desktop card that shows how much of your 5-hour and weekly limits is left in **Codex**, **Google Antigravity** and **Claude Code**, and when they reset. It is a single native program written in Rust with Win32, Direct2D and DirectWrite. There is no browser engine and no runtime to install.

![The quota card](docs/card.png)

Click a row to see totals and tasks, then click a task for its details. Everything opens in the same column and folds back by itself.

| Overview | One task |
| --- | --- |
| ![Overview with totals and running tasks](docs/overview.png) | ![Details of one task](docs/task.png) |

The screenshots use made-up data. The interface is in Chinese for now.

This is an unofficial tool. It is not affiliated with or endorsed by OpenAI, Google or Anthropic.

## What it does

- Shows the remaining 5-hour and weekly quota and a reset countdown for each client. Clients you don't use are hidden.
- Marks each client as waiting for you, running or sleeping, and moves the ones that need attention to the top.
- Adds up tokens, estimated API cost and cache hit rate for today and for the current quota week, the calendar week or a date range.
- Shows a task's model, context use, speed, tokens and estimated cost.
- Folds back from details to overview to card after the mouse leaves. Pin a level to keep it open.
- Hides at the top or right edge of the screen if you want it out of the way. Drag the card near that edge and click 缩进; it slides back out when you point at the thin strip it leaves. Click 不缩进, or drag the card away from the edge, to turn this off.

Costs are estimates from public API list prices. They are not what your subscription charges.

## Install

Download the zip from the [Releases](../../releases) page, unpack it into a folder you plan to keep, and run `AgentQuotaHUD.exe`. There is no installer and it needs no administrator rights. The program is not code-signed, so Windows SmartScreen may warn you the first time.

If you [build it yourself](#build), `scripts\deploy.ps1` copies the program to `%LOCALAPPDATA%\AgentQuotaHUD\bin` and starts it.

Right-click the card or the tray icon for the menu, which includes hide at the screen edge (贴边自动缩进), start at sign-in (开机自动启动, off by default), always on top (始终置顶), lock position (锁定卡片位置) and quit (退出).

## Requirements for each client

| Client | Tasks and tokens come from | Limits come from |
| --- | --- | --- |
| Codex | Session logs and the thread index in `~/.codex` | `codex app-server`, run briefly in the background |
| Antigravity | Local conversation data in `~/.gemini/antigravity` | The desktop app's own local server, so the app must be running |
| Claude Code | Conversation logs in `~/.claude/projects` | `claude -p /usage`, run in the background, so the command-line version must be installed and signed in |

Claude Code can also report its limits through its status line, which updates sooner when you work in a terminal:

```powershell
.\AgentQuotaHUD.exe claude-statusline --install   # --remove undoes it
```

This edits Claude Code's `settings.json`, after making a backup. An existing custom status line is left alone.

These data formats are internal to each client and can change without notice. If a number stays at `--`, a client update is the likely cause; please open an issue.

## Privacy

- The HUD itself only makes requests to `127.0.0.1`, to the Antigravity app. It has no telemetry and no update check. The official Codex and Claude programs it runs contact their own services, as they do when you use them.
- It does not read the credentials of Codex or Claude Code. For Antigravity it uses the local server's short-lived token and does not store it.
- It keeps its settings, usage totals, hashed account IDs and masked account names (such as `a***@example.com`) in `%LOCALAPPDATA%\AgentQuotaHUD`. Delete that folder to remove them.
- Task titles and folder names appear on the card. Keep that in mind when you share your screen or a screenshot. `dump` prints them too.

## Commands

```powershell
.\AgentQuotaHUD.exe                         # start the card, or show it if it is running
.\AgentQuotaHUD.exe dump                    # print quotas and tasks
.\AgentQuotaHUD.exe account-check codex     # query one client: codex, antigravity or claude
.\AgentQuotaHUD.exe quit                    # close the running card
```

## Build

You need a recent stable Rust (developed and tested with 1.95) and a resource compiler: `rc.exe` from the Windows SDK with the MSVC toolchain, or `windres.exe` with the GNU toolchain ([w64devkit](https://github.com/skeeto/w64devkit) has it).

```powershell
cargo test
cargo build --release
```

`cargo test render_screenshots -- --ignored` redraws the images in `docs`.

## Credits

Much of the monitoring engine and the drawing code comes from [Agent Monitor HUD](https://github.com/LH-03/agent-monitor-hud) 4.7.1 by LH-03 and contributors, used under the MIT License. The Antigravity field mapping was informed by [AGY Lens](https://github.com/xukp20/agy-lens). The smooth corners are adapted from [figma-squircle](https://github.com/phamfoo/figma-squircle).

## License

[MIT](LICENSE). See also the [third-party notices](THIRD-PARTY-NOTICES.txt). Product names belong to their owners; the client icons are [neutral marks](resources/icons/README.md), not official logos.
