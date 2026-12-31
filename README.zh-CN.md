# Agent Quota HUD

[English](README.md) · Windows 10/11 x64 · [MIT](LICENSE)

一张桌面小卡片，显示 **Codex**、**Google Antigravity** 和 **Claude Code** 的 5 小时额度、周额度还剩多少，以及什么时候重置。用 Rust、Win32、Direct2D 和 DirectWrite 写成，只有一个原生程序，不带浏览器内核，也不用安装运行时。

![额度卡片](docs/card.png)

点某一行可以看用量和任务，再点任务看详情。内容都在同一列里展开，之后会自动收回。

| 整体情况 | 单个任务 |
| --- | --- |
| ![整体情况，含用量合计和运行中的任务](docs/overview.png) | ![单个任务的详情](docs/task.png) |

截图使用的是虚构数据。

本项目是非官方工具，与 OpenAI、Google、Anthropic 没有关联，也未获其认可。

## 功能

- 显示每个客户端 5 小时额度和周额度的剩余比例与重置倒计时，没在用的客户端自动隐藏。
- 标出等待确认、运行中和休眠的客户端，需要您处理的排在最前。
- 统计今日用量，以及本额度周、自然周或自选日期内的 Token、估算 API 费用和缓存命中率。
- 查看单个任务的模型、上下文占用、速度、Token 和估算费用。
- 鼠标移开后从详情逐级收回到卡片，也可以固定在某一层。
- 可以贴在屏幕顶部或右侧自动隐藏：把卡片拖到边缘附近，点“缩进”，只留一条细边，鼠标移上去就滑出来。点“不缩进”或把卡片拖离边缘即可关闭。

费用按公开的 API 价格估算，不是订阅的实际扣费。

## 安装

从 [Releases](../../releases) 页面下载压缩包，解压到常用目录，运行 `AgentQuotaHUD.exe`。不用安装，也不需要管理员权限。程序没有代码签名，首次运行时 Windows SmartScreen 可能会提示。

如果[自行构建](#构建)，可以用 `scripts\deploy.ps1` 把程序复制到 `%LOCALAPPDATA%\AgentQuotaHUD\bin` 并启动。

右键卡片或托盘图标可以打开菜单，设置贴边自动缩进、开机自动启动（默认关闭）、始终置顶、锁定位置或退出。

## 各客户端的数据来源

| 客户端 | 任务和 Token | 额度 |
| --- | --- | --- |
| Codex | `~/.codex` 里的会话日志和任务索引 | 在后台短暂运行 `codex app-server` 查询 |
| Antigravity | `~/.gemini/antigravity` 里的本地对话数据 | 桌面版自己的本机服务，所以要开着桌面版 |
| Claude Code | `~/.claude/projects` 里的对话日志 | 在后台运行 `claude -p /usage`，所以要安装并登录命令行版 |

Claude Code 也可以通过状态行上报额度，在终端里使用时更新更快：

```powershell
.\AgentQuotaHUD.exe claude-statusline --install   # 用 --remove 撤销
```

这会修改 Claude Code 的 `settings.json`，修改前会先备份。已有自定义状态行时不会覆盖。

这些数据格式都是各客户端的内部格式，可能随时变化。如果某个数字一直是 `--`，多半是客户端更新后格式变了，欢迎提 issue。

## 隐私

- HUD 自身只请求 `127.0.0.1`，也就是本机的 Antigravity。没有遥测，也不检查更新。它运行的 Codex 和 Claude 官方程序会照常连接各自的服务。
- 不读取 Codex 和 Claude Code 的登录凭据。查询 Antigravity 时使用其本机服务的临时令牌，不保存。
- 设置、用量统计、账号 ID 的哈希和打码后的账号名（如 `a***@example.com`）保存在 `%LOCALAPPDATA%\AgentQuotaHUD`，删除该目录即可清除。
- 卡片上会显示任务标题和文件夹名，共享屏幕或截图时请留意。`dump` 命令也会输出这些内容。

## 命令

```powershell
.\AgentQuotaHUD.exe                         # 启动卡片；已在运行时则显示它
.\AgentQuotaHUD.exe dump                    # 输出额度和任务
.\AgentQuotaHUD.exe account-check codex     # 查询单个客户端：codex、antigravity 或 claude
.\AgentQuotaHUD.exe quit                    # 关闭正在运行的卡片
```

## 构建

需要较新的 Rust 稳定版（用 1.95 开发和测试），以及资源编译器：MSVC 工具链用 Windows SDK 的 `rc.exe`，GNU 工具链用 `windres.exe`（[w64devkit](https://github.com/skeeto/w64devkit) 自带）。

```powershell
cargo test
cargo build --release
```

`cargo test render_screenshots -- --ignored` 会重新生成 `docs` 里的截图。

## 致谢

监控引擎和绘图代码有很大一部分来自 LH-03 及贡献者的 [Agent Monitor HUD](https://github.com/LH-03/agent-monitor-hud) 4.7.1，按 MIT 许可证使用。Antigravity 的字段对应关系参考了 [AGY Lens](https://github.com/xukp20/agy-lens)，平滑圆角改编自 [figma-squircle](https://github.com/phamfoo/figma-squircle)。

## 许可证

[MIT](LICENSE)，另见[第三方声明](THIRD-PARTY-NOTICES.txt)。产品名称归各自所有者；客户端图标是[自绘的中性图形](resources/icons/README.md)，不是官方标志。
