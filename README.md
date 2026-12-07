# htb

一个把**本机全部 Claude Code 会话**流到 Telegram 的守护进程——**单向只读**：transcript 是唯一数据源，Telegram 只是纯输出频道，bot 对手机而言是一个只发不收的账号。守护进程直接扫 `~/.claude/projects/*/*.jsonl`：在被写的文件就是活会话，**不调用 herdr CLI**，不在 herdr 里跑的 claude 照样进流。

htb 是一个单文件 Rust 二进制：`cargo build --release` 后把 `target/release/htb` 放进 PATH（如 `~/bin`），herdr 的 `[[startup]]` 钩子经 PATH 拉起它（仅作插件宿主；守护进程本身不依赖 herdr）。无 `[[build]]` 段——升级就是重新编译替换二进制。

## 它推送什么

把 transcript 当日志 tail：每条 thinking、每条 text 各自成一条消息（💭 / ⏳），每条 tool_use 各自一条消息（🔧，参数全量不截断），tool_result 永不发送。`AskUserQuestion` / `ExitPlanMode` 作为普通 tool_use 流出去——这正是「agent 卡住等输入」在流里的可见形态。每条消息以 footer 收尾（标题、设备、目录、token 用量），模板可配。

多台设备共用一个 bot token：所有出站 Telegram 调用经过 [herdr-relay](relay/README.md) Cloudflare Worker（纯出站代理，白名单转发），bot token 只存在 Worker 的 secrets 里。

## 安装

```sh
cargo build --release
cp target/release/htb ~/bin/          # 任意 PATH 目录
herdr plugin link ~/Projects/herdr/herdr-telegram-bridge
```

配置（必填：`device`、`chat_id`（-100 开头的负整数）、`topic_id`（正整数）、`relay_url`、`relay_key`；id 写错了 daemon 会带着指名道姓的报错直接退出，而不是空转）：

```sh
cp config.example.toml "$(herdr plugin config-dir htb)/config.toml"
$EDITOR "$(herdr plugin config-dir htb)/config.toml"
```

herdr 启动时经 `[[startup]]` 钩子跑 `htb ensure` 拉起守护进程；也可手动：

```sh
htb ensure      # 未运行则启动守护进程
htb status      # 锁状态 + pid
htb stop        # 停止（flock 是唯一判据：真见到锁释放才算成功）
htb restart     # stop + ensure
htb test        # 发一条测试消息到中继
htb version     # 打印版本号
htb daemon      # 前台跑（开发用，日志直接落终端）
```

## 命令

```sh
cargo test              # 单测 + 子进程级 lock 集成测试
cargo clippy --all-targets
cargo build --release
```

## 调试

- 日志是插件状态目录的 `log.jsonl`（每行一个 JSON 对象：`ts` / `msg` 必有，发送类记录再带 `content` / `session` / `title` / `source`）。守护进程把 stderr 接到这个文件，接管前超 10MB 先截断；前台 `htb daemon` 的同一批日志直接落终端。
- 手动前台跑：`HERDR_PLUGIN_STATE_DIR=… HERDR_PLUGIN_CONFIG_DIR=… htb daemon`（env 不设则回退 XDG 布局，与生产共享同一份状态）。
- 排查「发送失败」看中继的 D1 `api_calls` 表（Telegram 的原话在里面），见 `relay/README.md`。

## 架构速览

单线程采集循环（1s 一轮）：扫 `~/.claude/projects/*/*.jsonl`（每文件一次 stat，被写的才打开读增量）→ 抽取标题/cwd → 渲染成消息 → 按 session 分组 `thread::scope` 并行发送（组内串行保序，组间并行）。**本机所有 Claude Code 会话都进流**（不限于 herdr pane），不调用 herdr CLI；标题/cwd 取自行内的 `ai-title`/`agent-name`/`cwd` 字段。游标全在内存、每轮零磁盘写（配置只在启动时读一次，改后 `htb restart` 生效），重启从 EOF 起绝不回放。守护进程持 flock 单例，`stop` 以锁释放为唯一成功判据。零全局状态文件、零信号 handler——SIGTERM 直接杀死进程，内核释放锁。

模块（导入方向无环）：

```text
config, logging, lock → tailer → render(footer) → telegram → spawn, feed → main
```
