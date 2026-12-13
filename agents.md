# agents.md — Everyday AI Agent 协作规范

> 这是 AI Agent 与人类协作者的项目入口。先读这一段，再按需跳到 `.rules/`
> 看具体约定，到 [docs/adr/](./docs/adr/) 读决策。

## 项目概览

**Everyday** 是一个 Rust 编写的本地 CLI 工具集，作为 AI Agent 的"数字双手"。
统一命令结构 `everyday <module> <action> [options]`，支持 Text / JSON 双输出，
JSON 为 AI 交互主模式。

- **语言：** Rust (edition 2024)
- **二进制名：** `everyday`
- **目标平台：** Linux / macOS / Windows（含 Apple Silicon aarch64）
- **异步运行时：** `tokio`
- **规划与进度：** **GitHub Issues**（`gh` CLI）——Phase 用 milestone、任务用带
  assignee 的 issue。详见 [文档约定](#文档约定)、
  [`docs/agents/issue-tracker.md`](./docs/agents/issue-tracker.md) 与
  [F019](./docs/adr/F019-github-issues-as-plan-tracker.md)。

## 何时使用本仓库

引用 [F003](./docs/adr/F003-module-scope-external-integration.md)：Everyday 只
封装**外部集成协议 / 状态 / 凭证**——IMAP、SMTP、CalDAV、RSS、note/todo/bookmark
本地 DB、Timeline 事件层——不封装 `fs` / `net` / `sys` / 剪贴板等通用能力（代理
用 shell / `curl` / `fd` / `rg` 即可直接完成）。模块提案必须先回答"封装了什么
shell 做不到的事"。

当前模块：

| 模块 | 范围 | 决策入口 |
| --- | --- | --- |
| `mail` | IMAP 列表 / 读 / 搜索；SMTP 发送；envelope 缓存 | [M001](./docs/adr/M001-imap-stack.md) – [M005](./docs/adr/M005-staleness-auto-sync.md) |
| `cal` | CalDAV 日历：列出 / 创建 / 删除 | [C001](./docs/adr/C001-caldav-stack.md) – [C003](./docs/adr/C003-cal-provider-window-filter.md) |
| `rss` | RSS / Atom 订阅聚合 | [F008](./docs/adr/F008-rss-module.md) |
| `note` | 笔记 / 知识库（本地 SQLite） | [R019](./docs/adr/R019-remove-notion-provider.md)；前身 [N001](./docs/adr/N001-notion-note-module.md)（已废弃） |
| `todo` | 待办：add / start / complete / delete（本地 SQLite） | [R019](./docs/adr/R019-remove-notion-provider.md)；[T002](./docs/adr/T002-todo-delete-action.md) |
| `bookmark` | 书签：add / list（本地 SQLite） | [R019](./docs/adr/R019-remove-notion-provider.md)；前身 [B001](./docs/adr/B001-bookmark-dual-provider.md)（已废弃） |
| `timeline` | 跨模块统一事件层（append-only log） | [L001](./docs/adr/L001-append-only-event-log.md) – [L013](./docs/adr/L013-from-explicit-error.md) |
| `config` | 配置查看 / 修改；走 Executor trait | [R012](./docs/adr/R012-config-executor-trait.md) |
| ~~`memory`~~ | Agent 结构化事实笔记本（append-only 三元组）；**已于 v0.21.0 移除** | [K006](./docs/adr/K006-remove-memory-module.md)；前身 [K005](./docs/adr/K005-memory-module-deprecation.md)、[K001](./docs/adr/K001-memory-module.md) – [K004](./docs/adr/K004-memory-single-instance.md) |
| `search` | 跨模块统一搜索（聚合各模块 Searchable） | [S001](./docs/adr/S001-search-architecture.md) – [S007](./docs/adr/S007-mail-search-local-cache.md) |
| `auth` | 凭据 / login 收拢到顶层 auth 模块 | [R013](./docs/adr/R013-auth-module-consolidation.md) – [R015](./docs/adr/R015-auth-credential-io.md) |
| `sync` | WebDAV 跨设备文件级同步 | [D001](./docs/adr/D001-webdav-file-sync.md) – [D003](./docs/adr/D003-auto-sync-cli-boundary.md) |
| `mcp` | MCP server（stdio）：把各模块 (module, action) 投影为 MCP tools | [F014](./docs/adr/F014-mcp-module.md) |
| `daemon` | 常驻同步 + 独立 cron 任务调度循环 | [F016](./docs/adr/F016-daemon-sync-scheduler.md)、[F017](./docs/adr/F017-task-module.md) |
| `task` | 用户自定义无 shell 命令执行、历史与 cron 调度 | [F017](./docs/adr/F017-task-module.md) |

## 文档约定

Agents 与协作者在改代码前，按以下顺序读：

1. 本文件（入口）
2. **GitHub Issues** —— `gh issue list --state open --label ready-for-agent`
   看当前可认领的工作；认领后 `gh issue edit <n> --add-assignee @me`
3. 相关 [`.rules/*.md`](./.rules/RULES.md) 主题规则
4. 相关 ADR（设计决策）

每个文档的"产权"边界：

| 文档 | 内容 |
| --- | --- |
| `agents.md` | 项目入口、技术栈、模块清单、文档约定 |
| [`.rules/`](./.rules/RULES.md) | 非决策类约定（workflow / style / testing / security / commit / justfile / crate 踩坑 / **注释策略**） |
| [`docs/adr/`](./docs/adr/README.md) | 每个架构决策的"上下文 / 决策 / 备选 / 影响"（F/M/C/N/T/B/L/R/S/K/D/G 系列）+ 时间序索引 |
| [`CONTEXT.md`](./CONTEXT.md) | 领域术语表（仅定义，不涉及实现） |
| [`docs/releases.md`](./docs/releases.md) | 发版流水（每版一行 + 主相关 ADR） |
| [`docs/agents/`](./docs/agents/issue-tracker.md) | 追踪器约定（issue tracker / triage labels / domain docs） |
| **GitHub Issues** | 当前规划、在飞工作、Phase milestone（[F019](./docs/adr/F019-github-issues-as-plan-tracker.md)） |
| `README.md` / `README_ZH.md` / `skills/` | 终端用户与 Agent 用户文档 |

**仓库根不放规划文件。** `progress.md` / `task_plan.md` 已按
[F019](./docs/adr/F019-github-issues-as-plan-tracker.md) 删除：Phase → milestone、
任务 → 带 assignee 的 issue、设计决策 → ADR、约定 → `.rules/`。不要重新创建它们，
也不要新建同类文件。

跨文档引用都用相对路径。每次提交后跑 `just check-links` 验证引用未腐烂（见
[`.rules/06-justfile.md`](./.rules/06-justfile.md)）。

## 完成一个任务后

按 [`.rules/01-workflow.md`](./.rules/01-workflow.md) §"Finishing a task" 执行
五步：

1. 质量门禁 `just ci`（format / clippy / test / build / typos / deny 全绿——工具栈见 [G001](./docs/adr/G001-quality-tools-suite.md)）
2. `just check-links`（跨文档引用完整性）
3. **ADR 抽取**——决策性内容推进 ADR；`.rules/` 只留约定，issue 只留执行痕迹
4. `git commit` 按 [`.rules/05-commit.md`](./.rules/05-commit.md)
5. `gh issue close <n> --comment "..."` 关闭工单并写明 ADR id

发版流程见
[`.rules/01-workflow.md`](./.rules/01-workflow.md) §"Release (runbook summary)"。

## Agent skills

### Issue tracker

Issue 与 PRD 存于本仓库的 GitHub Issues，用 `gh` CLI 操作。
见 `docs/agents/issue-tracker.md`。

### Triage labels

五个规范角色，默认标签词汇：`needs-triage` / `needs-info` /
`ready-for-agent` / `ready-for-human` / `wontfix`。
见 `docs/agents/triage-labels.md`。

### Domain docs

单上下文（single-context）——根目录一个 `CONTEXT.md` + `docs/adr/`。
见 `docs/agents/domain.md`。
