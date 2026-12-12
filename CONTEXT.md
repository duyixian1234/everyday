# CONTEXT.md — Everyday Modules

> 领域术语表。仅定义概念，不涉及实现细节。
> 决策记录见 `docs/adr/`。
>
> 每个模块独立成节：Timeline / Mail Cache / 其他后续模块。

## 核心概念

### 日期序号 ID（date-seq id）
本地实体主键标识，形如 `{模块前缀}{YYYYMMDD}-{PID}-{当日序号}`（如 `n20260814-1a2b-001` = "2026-08-14 当天进程 1a2b 创建的第 1 条笔记"）。模块前缀：`n`（note）/ `t`（todo）/ `b`（bookmark）/ `m`（memory）/ `ev`（timeline 事件）/ `mc`（email cache）/ `ri`（rss）/ `tk`（task run）。`YYYYMMDD` 为创建时刻的**本地时区自然日**；序号为当日该前缀独立从 `001` 起算（超出 999 自然扩展位数）；**PID 段（hex）保证跨进程唯一**——CLI 每次命令都是新进程，无 PID 段时同一天第二次写同前缀必然撞号（SQLite 主键兜底会直接报错）。新格式（v0.17.1 起）与旧格式（`{前缀}{纳秒hex}-{PID}-{计数器}`）共存，均为合法 id；引用一律按精确字符串匹配。见 [R021](docs/adr/R021-date-sequence-id.md)。

### Task（用户自定义任务）
`[tasks.<name>]` 中的一条命名命令定义。`command` 是直接启动的可执行文件或路径，
`args` 是按空白拆分的固定 argv；执行不经过 shell、无变量插值。任务可手动运行，也可
通过 5 段 cron `schedule` 由 daemon 的独立调度循环触发。

### Task Run（任务执行记录）
一次 task 执行的不可变审计记录，主键前缀 `tk`，存于 `task.db`。记录命令、配置参数、
额外参数、最终 argv、cwd、开始时间、耗时、退出码及 `success` / `failed` / `timeout`
状态；捕获开启时另存 stdout/stderr（每流最多 64 KiB）。

### Task Schedule State（任务调度状态）
每个有 cron 的 task 的下一次到期时间。daemon 每轮对到期任务最多执行一次，然后直接
滚动到 `cron.after(now)`；停机期间错过的窗口不形成补跑队列。

### Timeline
统一的事件存储层。将 Mail / Calendar / RSS / Todo / Note / Bookmark 等模块产生的事件标准化为**只追加日志（append-only log）**，提供统一查询。Timeline 回答的是"过去发生了什么"，而非"当前状态是什么"。当前状态由日志顺序重放派生。

### Timeline Event
Timeline 中的一条不可变记录，表示"某事在某时刻发生了"。一旦写入永不修改（除非同步去重或显式清理）。一个事件的标识由自然键 `(source, ref_id, event_type, timestamp)` 唯一确定——同一个 `ref_id` 可对应多条事件（如一个 todo 的 created 与 completed 是两条独立事件）。

### Source
事件的来源模块。稳定枚举值：`mail` / `cal` / `rss` / `todo` / `note` / `bookmark`。不编码账户信息。

### Account
事件所属的来源账户名（如 `work` / `personal`）。Schema 一等列，纳入自然键。RSS 无账户概念，该列为 NULL。本地单账户模块（todo/note/bookmark）取配置中的账户名。

### 自然键
`(source, COALESCE(account, ''), ref_id, event_type, timestamp)`。用于同步幂等：相同窗口重复同步不产生重复行。跨账户的相同 `ref_id` 因 `account` 不同而视为不同实体。

### Event Type
事件的语义类型，由各 source 自定义。同一 `ref_id` 的不同 `event_type` 代表该实体的不同生命周期时刻。

各 source 的 `event_type` 约定：

| Source | event_type | timestamp 取值 | 同步模式 |
|---|---|---|---|
| `mail` | `received` / `sent` | 邮件 Date header | 追加 |
| `rss` | `published` | 文章发布时间 | 追加 |
| `bookmark` | `added` | 收藏时刻 | 追加 |
| `todo` | `created` / `started` / `completed` / `deleted` | 状态切换时刻 | 追加 |
| `note` | `created` / `updated` | 创建 / 更新时刻（`updated_at`） | 追加 |
| `cal` | `scheduled` | 会议开始时间 | **窗口刷新** |

### 同步模式（Sync Mode）
- **追加（Append）**：mail / rss / bookmark / todo / note。按自然键 `(source, ref_id, event_type, timestamp)` 幂等写入，重复同步不产生重复行。
- **窗口刷新（Window Refresh）**：仅 `cal`。同步时先删除当前窗口内 `source='cal'` 的旧行，再插入当前快照。理由：日历事件是"未来投影"而非"已发生动作"，reschedule / delete 会改变投影内容，强行塞进纯 append 模型会产生同一会议的多条幽灵记录。

### 软删除（Soft Delete）
Todo 的 `deleted` 事件类型作为软删除标记。查询时默认过滤已标记 `deleted` 的 `ref_id`。append-log 不物理撤回已写事件，仅以 `deleted` 事件表示删除意图。

### TimelineProvider
各模块实现的 trait，向 Timeline 吐出事件。与 `Executor`（响应用户命令）正交——一个模块可同时实现两者。Provider 无状态：只接收编排器传入的 `TimeWindow`，返回该窗口内的事件快照与同步模式。水位（last_sync）由编排器在 timeline.db 的 `sync_state` 表中管理，不由 provider 持有。

### Sync 编排器
Timeline sync 的协调层。职责：从 `sync_state` 读取各 (source, account) 的水位 → 构造 `TimeWindow { from: last_sync, to: now }` → 遍历 `TimelineProviderRegistry` 调用各 provider 的 `sync()` → 按返回的 `SyncMode`（Append / WindowRefresh）写入 events 表 → 更新水位。

### TimelineProviderRegistry
独立于 `ModuleRegistry`（后者用于 `Executor` 命令分发）。构建时注入 `Arc<Config>`，遍历 config 中配置的账户，为每个 (source, account) 构造一个 provider 实例。

### Pull 模型
所有 source 统一由 sync 编排器拉取，包括本地模块（todo/note/bookmark）。本地模块不在写操作时 push 事件——它们的 provider 在 sync 时查询各自 SQLite 表（按 `created_at`/`updated_at` 增量）转为事件。模块间无横向依赖：timeline 作为上层消费者拉取，方向单向。

### 查询与同步的分离
`timeline` 查询只读 SQLite（毫秒级，符合 < 100ms 冷启动预算），不自动触发 sync。需要新数据时显式 `everyday timeline sync`。查询支持 `--sync` flag 主动触发一次 sync 再查。

### 首同步水位
`sync_state` 表初始为空时，首次 sync 的 `from = now - 30天`（默认回看窗口）。用户可 `timeline sync --since 2026-01-01` 覆盖。不做全量历史拉取（mail 全量极慢）。`sync_state` 存 `first_sync_done` 标志。

### Cal 窗口边界
cal 的窗口刷新模式窗口 = `[last_sync, now + 7天]`（前看 7 天）。实用例外：`timeline today` / `timeline week` 需显示未来几天的安排。未来事件按 timestamp 过滤，不影响纯过去查询（`timeline yesterday` 不命中未来事件）。

### 时间存储与时区
事件 `timestamp` 存 UTC（RFC3339 带 `Z` 结尾），保证字典序 = 时间序（带不同时区偏移的 RFC3339 字符串字典序与时间序不一致，故必须统一存 UTC）。查询时用 `chrono::Local` 算本地日期边界（如 `timeline today` 在杭州 22:00 执行 → 本地 `[2026-07-11T00:00+08, 23:59:59+08]` → 转 UTC `[2026-07-10T16:00Z, 2026-07-11T15:59:59Z]` 查询）。输出时把 UTC timestamp 转回本地时间显示。

### 数据库位置
固定 `~/.config/everyday/timeline.db`，单库聚合所有 source/account 事件。不暴露多账户路径。首版不实现 `[timeline] db_path` 覆盖配置。

### Schema
- `events` 表：`id`（代理主键日期序号 ID）、`source`、`account`（NULL for rss）、`event_type`、`timestamp`（RFC3339 UTC）、`title`、`summary`、`ref_id`、`metadata`（JSON）、`created_at`（写入时刻）。
- `ux_events_natural` 唯一索引：`(source, COALESCE(account,''), ref_id, event_type, timestamp)`——幂等去重，COALESCE 处理 rss 的 NULL account。
- `ix_events_time_source` 索引：`(timestamp, source)`——覆盖主查询模式。
- `sync_state` 表：`(source, COALESCE(account,''))` 主键、`last_sync`、`first_sync_done` 标志。

### ref_id
事件引用的实体在来源系统中的稳定标识（如邮件 `<account>:<IMAP UID>`、日历 VEVENT UID、todo 的本地 id）。用于跨多条事件关联同一实体的生命周期。

### Provider 范围
`todo` / `note` / `bookmark` 仅有一个 provider：**local**（本地 SQLite，别名 `sqlite`）。TimelineProvider 直接查模块自己的 SQLite 表（按 `created_at`/`updated_at` 增量），毫秒级。无远程 provider（Notion 支持已于 v0.13.0 移除，见 [R019](docs/adr/R019-remove-notion-provider.md)）。

### 各 source 字段映射
| source | event_type | title | summary | ref_id | metadata |
|---|---|---|---|---|---|
| `mail` | `received`/`sent` | Subject | `From/To` 前 200 字符 | `<account>:<UID>` | `{from,to,folder,message_id}` |
| `cal` | `scheduled` | iCal SUMMARY | `LOCATION + DTSTART-DTEND` | VEVENT UID | `{calendar,location,start,end,attendees}` |
| `rss` | `published` | 文章标题 | 摘要前 200 字符 | guid/link | `{feed,url,link,author}` |
| `todo` | `created`/`started`/`completed`/`deleted` | todo title | `""` | todo id | `{status,due,priority}` |
| `note` | `created`/`updated` | note title | `""` | note id | `{props:{...}}` |
| `bookmark` | `added` | bookmark title | url | bookmark id | `{url,tags:[...]}` |

### 本地 provider 的事件粒度
本地 provider 从"当前态快照"拉取，非完整转移历史。降级语义：
- **todo**：`created`（`created_at`）+ 当前状态映射的事件（`updated_at` 变化时生成，如 `completed`）+ `deleted`（`deleted_at` 非空时）。多次转移合并为一条最新态事件（Todo→In Progress→Done 间只生成 `completed`）。
- **note**：`created`（`created_at`）+ `updated`（`updated_at`）。多次更新合并为一条。
- **bookmark**：`added`（`created_at`）。
- **删除的可见性**：`todo delete` 为软删除（`deleted_at` 列），已删行对全部读路径不可见（读走 `active_todos` 视图）。bookmark 目前无 delete action；将来加 delete 时沿用同一软删除语义。详见 [R024](docs/adr/R024-local-provider-soft-delete.md)。

### Sync 执行模型
- **Best-effort + 逐 provider 水位**：每个 provider 独立 try/catch。成功的更新 `sync_state` 水位，失败的跳过（水位不变，下次 sync 重试该窗口）。一个坏源不阻塞其他源。sync 整体返回成功，输出标注失败项。
- **按 source 分组并行**：不同 source 的 provider 并行执行（`futures::join_all`），同 source 的多账户串行（避免同服务器限流）。本地 provider（todo/note/bookmark）毫秒级，串行无感。
- **输出**：文本模式逐 provider 统计（events 数 / 失败原因）；JSON 模式结构化 `{providers_total, providers_ok, providers_failed, events_synced, details:[...]}`。
- **CLI**：`timeline sync`（全量）、`--source mail,cal`（过滤）、`--since 2026-06-01`（覆盖回看窗口）。

### 文件结构
```
src/
├── modules/
│   ├── mod.rs               # +1 行注册 TimelineModule
│   ├── timeline.rs          # Executor impl（响应 everyday timeline 命令）
│   └── timeline/            # timeline 内部子模块
│       ├── mod.rs           # TimelineProvider trait + SyncMode + TimeWindow
│       ├── store.rs         # timeline.db 读写（events / sync_state 表）
│       ├── orchestrator.rs  # sync 编排器（遍历 providers、水位管理、并行）
│       └── providers.rs     # 各 source 的 provider adapter（调各模块 fetch_for_timeline）
```

### Provider adapter 模式
各模块暴露 `pub async fn fetch_for_timeline(window: &TimeWindow) -> Result<Vec<TimelineEvent>>` 数据获取函数。timeline/providers.rs 为每个 source 写 adapter，调用各模块的 `fetch_for_timeline` 并转换为 `TimelineEvent`。依赖方向：timeline → 各模块（单向），各模块不依赖 timeline 类型定义。

### TimelineModule 注册
TimelineModule 实现 `Executor`，注册到 `ModuleRegistry`。`name()` = `"timeline"`，`actions()` = `[today, yesterday, week, month, sync]`（无 action = today）。不在 TimelineProviderRegistry 里——它是消费者（Executor），不是数据源（Provider）。timeline 走正常 ModuleRegistry 分发，无需 main.rs 特殊拦截（与 config 模块不同）。

### 初始化与空状态
- timeline.db 懒创建：首次查询或 sync 时 `connect()` + `create_if_missing`（复用 `local.rs::connect`）。
- 空状态（未 sync）：`timeline today` 返回空列表，不报错。文本 "no events"；JSON `[]`。
- 首次 sync：所有 provider 的 `last_sync` 缺失 → `from = now - 30天` → 全量回填近 30 天。

### Sync
从各数据源拉取事件并写入 Timeline 日志的过程。同步以增量窗口进行，幂等重放（相同窗口重复同步不产生重复行，靠自然键约束）。

### 查询 CLI
- `everyday timeline`（无 action）= `today`。
- 预设：`today` / `yesterday` / `week`（周一到周日，ISO 8601）/ `month`（自然月 1 日到月末）。边界按本地时区 00:00–23:59:59，转 UTC 后查询。
- 自定义范围：`--from YYYY-MM-DD` / `--to YYYY-MM-DD`（本地日期，00:00 / 23:59:59）。
- 过滤：`--source mail,todo`（逗号分隔枚举）、`--account work`（单值过滤，复用全局 flag 语义为"过滤显示"而非"选操作账户"）。
- `--limit N`（默认 100，0 = 无上限）。
- `--sync`：查询前触发一次 sync 再查。

### 查询输出
- 排序：timestamp 降序（最新在上）。
- 文本表格列：`TIME`（本地 `MM-DD HH:MM`）/ `SOURCE` / `TYPE` / `TITLE`。summary 不进表格。
- JSON 数组：每元素含 `id` / `source` / `account` / `event_type` / `timestamp`（UTC RFC3339）/ `title` / `summary` / `ref_id` / `metadata`。

---

## Memory

> Agent 的私人结构化事实笔记本。与 Timeline（时间戳事件）和 Note（自由文本）正交——本节定义"无时间点的稳定事实"领域。
> 设计决策见 [`docs/adr/K001`](docs/adr/K001-memory-module.md) – [`K004`](docs/adr/K004-memory-single-instance.md)。
> **本模块已冻结并排期移除（[K005](docs/adr/K005-memory-module-deprecation.md)）**：现有动作行为不变、继续可用，但不再演进；`everyday memory export` 是移除前的数据出口。本节术语描述的是**仍在运行的代码**，不是现行演进方向。

### Memory
Memory 模块（`everyday memory <action>`）存储 agent 关于 user / project / world 的稳定结构化事实——偏好、关系、项目元数据、技术知识。本地 SQLite 单实例，无外部协议、无凭证、无网络；与 Timeline（"X 在 T 时刻发生"）和 Note（"以下是一段散文"）形成三分天下。模块已冻结（[K005](docs/adr/K005-memory-module-deprecation.md)）。

### Triple（三元组）
单个 memory 事实，形如 `(subject, predicate, object)`。例如 `(user, prefers, rust)`。三个 TEXT 字段；与 RDF / SPARQL 无关系。

### Memory row
`memory` 表的一行：`id`（TEXT 日期序号 ID 主键）、`subject` / `predicate` / `object`（NOT NULL TEXT）、`confidence`（REAL ∈ [0.0, 1.0]，默认 1.0）、`source`（TEXT 自由 provenance 标签，可空）、`created_at`（RFC3339 UTC 毫秒精度）、`deleted_at`（RFC3339 UTC，软删除标记，可空）。无复合自然键；幂等完全由 agent 自己负责。

### Current state（当前态）
对每个 `(subject, predicate, object)`，取 `MAX(created_at) WHERE deleted_at IS NULL` 的那一行。所有读命令（`get` / `relation` / `list` / `graph`）默认走当前态视图。`memory history` 是 v1 唯一返回全历史（含 deleted 行）的命令。当前态视图以 SQLite 3.25+ 窗口函数 `ROW_NUMBER() OVER (PARTITION BY subject, predicate, object ORDER BY created_at DESC)` 实现。

### Append-only versions
数据模型是 **append-only**——同一三元组再次 `add` 创建新行（新 `id`、新 `created_at`），旧行保留；当前态视图自动选最新。与项目 append-only 哲学一致（[L001](docs/adr/L001-append-only-event-log.md)），支持 agent 自省（"我曾认为 X，现在 Y，留痕可查"）。

### Soft delete
`memory delete <S> <P> <O>` 将**当前态行**（即 `MAX(created_at) WHERE deleted_at IS NULL AND (s,p,o) = (?,?,?)` 那一行）的 `deleted_at` 设为 `now()`。已删除当前态再次 delete → `AgentError::InvalidArgument("already deleted")`。删除不存在的当前态 → `AgentError::InvalidArgument("triple not found or already deleted")`。已删行保留在表中，所有当前态查询默认过滤；`memory history` 始终返回全量。

### Resurrection（复活）
delete 后再 add 同一三元组 → 新行（`deleted_at` NULL），append-only 历史自然形成：原行（带 `deleted_at`）+ 复活行（`created_at` 更新）。v1 不提供独立的 `undelete-by-id` 命令——`add` 即复活动词。

### Confidence
`REAL ∈ [0.0, 1.0]`，越界 → `AgentError::InvalidArgument`。默认 1.0（"agent 没指定 = 完全置信"）。Confidence 演进通过 append-only 版本记录：`(user, prefers, java, 0.5, conv, T1)` → `(user, prefers, rust, 0.9, explicit, T2)`，`memory get user` 返回 T2 行，`memory history user prefers rust` 返回空（object 不同），agent 通过 subject + 时间窗查询可还原完整时间线。

### Source
自由文本 provenance 标签：`conversation` / `explicit` / `inferred` / `user_correction` 等，agent 自填。**不约束**——agent 决定词汇表。供 agent 后续过滤（"只信 `explicit` 来源"）。

### Storage location
`~/.config/everyday/memory.db`——独立 SQLite 文件，**不**与 `timeline.db` / `mail_cache.db` 共享。理由：写入模型不同（append-only triples vs append-only events vs append-only envelopes）、失败域独立、迁移节奏不同。详见 [K004](docs/adr/K004-memory-single-instance.md) 与 [K001](docs/adr/K001-memory-module.md) §Storage。

### No account column
Memory 单实例全局，无 `account` 列。多 agent 隔离靠 subject 命名约定（见下）。`auth` 模块**不**被 memory 调用——无 `everyday auth login --module memory`。

### Subject naming convention（写进 skill.md，不强制）
推荐的 subject 形式：`domain:entity` 或层级 `domain:subdomain:entity`。例：`user` / `project-everyday` / `tech:rust` / `agent:self` / `team:backend:alice`。程序不解析、不校验——agent 自治。比 schema 加 `account` 列灵活：可任意粒度（per-user、per-project、per-team、per-domain），跨 agent 共享 facts 不冲突。

### Schema
```
memory(
    id          TEXT PRIMARY KEY,           -- 日期序号 ID
    subject     TEXT NOT NULL,
    predicate   TEXT NOT NULL,
    object      TEXT NOT NULL,
    confidence  REAL NOT NULL DEFAULT 1.0,  -- [0.0, 1.0]
    source      TEXT,                       -- 自由文本 provenance
    created_at  TEXT NOT NULL,              -- RFC3339 UTC 毫秒
    deleted_at  TEXT                        -- RFC3339 UTC，软删除
)
ix_memory_spo_created        (subject, predicate, object, created_at DESC)
ix_memory_subject_created    (subject, created_at DESC)
ix_memory_subject_predicate  (subject, predicate, created_at DESC)
ix_memory_created_at         (created_at DESC)
```

### Graph query（memory graph）
`memory graph <SUBJECT> [--depth N] [--include-deleted]`——顺向 BFS（subject → object），depth 默认 2、最大 5；操作当前态（`deleted_at IS NULL` 默认过滤，`--include-deleted` 显示）；环检测用 visited set；文本输出 markdown 缩进列表，JSON 输出嵌套树。详见 [K002](docs/adr/K002-memory-graph-query.md)。

### Searchable 集成
Memory 实现 `Searchable` trait，参与 `everyday search` 跨模块聚合。当前态 `(subject OR predicate OR object)` 三字段 GLOB 匹配；`Hit.id = "memory:<row_id>"`，`Hit.title = "{s} {p} {o}"`，`Hit.snippet = ""`；与 [S003](docs/adr/S003-query-semantics.md) token 语义 + [R008](docs/adr/R008-sql-glob-not-like.md) GLOB 约定一致。详见 [K003](docs/adr/K003-memory-searchable.md)。

### Boundary: memory vs timeline vs note
- **timeline** = 时间戳事件（"X 在 T 发生"）——append-only 事件日志
- **memory** = 跨时间稳定事实（"X 是 Y"）——append-only 三元组库
- **note** = 可读文本（"以下是散文"）——本地 Markdown/散文

判定问题："这条信息有没有确定的时刻 T，过了 T 它就成历史？" 有 → timeline；没有 → memory。内容是不是给人读的散文？是 → note。

### v1 命令集（8）
`add` / `get` / `relation` / `list` / `delete` / `graph` / `history` / `export`。详见 [K001](docs/adr/K001-memory-module.md) §v1 commands（前 7 个）与 [K005](docs/adr/K005-memory-module-deprecation.md)（`export`）。

### Semantic correctness
程序**不**校验三元组的语义合法性（predicate 是否"事实形"、object 是否合理等）——这是 agent 的责任。规则写进 `skills/everyday-cli/references/MEMORY.md`，不在代码层强制。用户原话："memory 是由具体的 agent 发起的，不应在程序中限制"。

### 错误模型
不开新 `AgentError` 变体，全部走现有 `InvalidArgument` / `Io`：
- confidence 越界 → `InvalidArgument`
- depth 越界（< 1 或 > 5）→ `InvalidArgument`
- delete 不存在 / 已删除的当前态 → `InvalidArgument`
- SQLite IO 失败 → `Io`

`export` 不新增错误路径：空库是合法完整状态，返回 `count: 0`。

### Export（导出信封）
`everyday memory export` —— 把**整张 `memory` 表**（非 `current_state_view`）导出为单个 JSON 文档，因此历史版本与软删除行都在其中；这是唯一能取出视图所隐藏数据的动作。信封 `{export_version, exported_at, count, facts[]}`，`export_version` 是承重字段（没有它，未来读者无法判断归档文档的形状）。恒定输出 JSON、不受全局 `--json` 影响；按 `id` 排序——**该顺序稳定可复现，但不是时间顺序**（日期序号 ID 的 hex PID 段不补零，且旧格式 id 自成一段），需要时间序请自行按 `created_at` 排序或改用 `history`。**无 `import`**。详见 [K005](docs/adr/K005-memory-module-deprecation.md)。

### Deferred to v2（已取消）
下列项**不会实现**——模块已冻结（[K005](docs/adr/K005-memory-module-deprecation.md)），"延后"实为取消：
- `memory undelete-by-id <id>` — 按 row id 精确复活特定历史行（区别于"add 新版本"）
- `memory search <query>` — embedding 语义检索
- `memory merge <S> <P>` — 冲突事实合并
- `memory expire <S> <P> <O> --ttl DURATION` — TTL 自动过期
- `memory cleanup` — 物理 GC `deleted_at IS NOT NULL` 行
- `memory stats` — 库规模 / 分布指标
- 多实例 / per-agent partition（若 v1 单实例被证不足）

---

## Auth

> 凭据与认证层。设计决策见 `docs/adr/R013` `R014` `R015` `R020`。

### Credential（凭据）
用于向外部服务认证某账户的秘密（密码或 API token）。默认只存于 OS keyring，永不写入配置文件或日志。**例外（R020，显式 opt-in）**：当 keyring 后端不可用时，凭据可改从环境变量读取——需开启 `[auth] env_credentials = true` 或 `EVERYDAY_ENV_CREDENTIALS=1`，变量名 `EVERYDAY_<MODULE>_<ACCOUNT>_PASSWORD`。环境变量来源的凭据对每个子进程可见，属已知风险。

### Env fallback（环境变量回退）
keyring 后端不可用（headless 服务器 / CI / 沙箱）时的受控例外。**读取链 `keyring → env → 报错`**：keyring 命中永远优先；keyring 缺失或不可用且回退已开启时才查 env。仅影响**读取**——`login` 永远写 keyring，`logout` 永远删 keyring，env 变量只能由用户自行 export / unset。

### AuthStrategy（认证策略）
按 (module, account) 派生出的凭据分类，决定如何存储与验证：
- `Password`：`mail` / `cal` / `webdav`。keyring user = `account.username`；验证走 IMAP / CalDAV / WebDAV 真实登录；env 回退适用于此类。
- `None`：`note` / `todo` / `bookmark`（local/sqlite）与 `rss`。无凭据，无需存储或验证。

### auth 模块
顶层命令 + 共享模块，独占凭据的完整生命周期（store / get / delete / verify）。各模块改调 `auth::get_credential` 或 `auth::get_credential_with_user` 而非自行读 keyring。

### verify（认证）
证明已存凭据有效的行为——连接外部服务（IMAP/CalDAV 登录）。与"凭据存储"正交：`auth login` 默认只存，`verify` 是显式可选步骤（`--verify` flag 或独立 `auth verify` 动作）。verify 走同一读取链，env 来源的凭据同样可验证。

### credential status（凭据状态）
`auth list` 为每个 (module, account) 报告的状态，四态：
- `stored` — keyring 命中。
- `env` — keyring 无条目但 env 回退开启且变量存在。
- `missing` — 两者皆无。
- `not_required` — 该账户 provider 无需凭据（local/sqlite、rss），无可存、无可验。

---

## Action Backend（动作层）

> note / todo / bookmark 动作执行层的依赖倒置抽象。与 read 侧 `Provider`（`TimelineProvider` / `Searchable`）正交。
> 设计决策见 [R016](docs/adr/R016-action-backend-di.md) / [R017](docs/adr/R017-backend-layout-scope.md) / [R018](docs/adr/R018-backend-domain-mocks.md)。

### Backend（动作层后端）
动作执行层（响应用户 `everyday <module> <action>` 命令）的抽象接口，面向"对某实体的写/读动作"，而非 Timeline 的"事件投影"。每个模块有一个 trait：`NoteBackend` / `TodoBackend` / `BookmarkBackend`。与 `TimelineProvider`（见上）/ `Searchable`（见 [S001](docs/adr/S001-search-architecture.md)）**同名不同义**——后者是 read 侧、跨模块、无状态的事件/搜索源；`Backend` 是动作侧、模块内、有状态的存储后端。

### for_account（Backend 工厂）
`NoteBackend::for_account(&Account) -> Result<Box<dyn NoteBackend>>`。集中完成 backend 构造（唯一实现为 `Local*Backend`；模块动作代码只调 `for_account` 拿 `Box<dyn NoteBackend>`，**永不**出现 provider 分支或 keyring 读取）。自 v0.13.0（[R019](docs/adr/R019-remove-notion-provider.md)）起不再有 notion 分支与 token 读取。

### Local*Backend
`Backend` trait 的本地实现：`LocalNoteBackend` / `LocalTodoBackend` / `LocalBookmarkBackend`（包装本地 SQLite 实现，返回 domain 类型）。

### Domain type（动作层域类型）
Backend 方法返回的强类型结构体（如 `NoteSummary` / `NoteDetail` / `TodoItem` / `BookmarkItem`），模块负责把它渲染成 `Output`。与 `Output`（[F001](docs/adr/F001-cli-shape.md)）的区别：domain type 是"数据"，`Output` 是"展示"。

### Mock*Backend（测试替身）
in-memory `MockNoteBackend` 等，注入动作层单测，证明动作层与具体存储实现无关（[R018](docs/adr/R018-backend-domain-mocks.md)）。

---

## Mail Cache

> `mail` 模块的本地缓存层。独立于 Timeline.db。
> 决策见 ADR [M002](docs/adr/M002-imap-connection-pool.md)、[M003](docs/adr/M003-envelope-cache.md)、[M004](docs/adr/M004-uid-watermark-sync.md)、[M005](docs/adr/M005-staleness-auto-sync.md)。

### Mail Cache

`mail` 模块的本地 envelope 缓存层。位置 `~/.config/everyday/mail_cache.db`。目的：让 `mail list` 默认查本地（毫秒级），仅 sync 时走 IMAP 网络。

### Envelope

一封邮件的摘要信息，用于列表展示与基础过滤：`(uid, folder, account, date, from, subject, flags, message_id, size, to, fetched_at)`。**不含 body / attachments**——读完整邮件仍走 IMAP `BODY[]`（见 `mail read`）。Envelope 是 IMAP `ENVELOPE` fetch 字段的本地映射（IMAP envelope 不含 flags / size，此处扩展）。

### 主键语义

`(account, folder, uid)` 复合主键。IMAP UID 是 **folder-scoped**——同一封邮件在不同文件夹有不同 UID；同一 (account, folder) 内 UID 单调递增（除非 UIDVALIDITY 变更）。复合主键准确表达这一约束。

### UID Watermark（水位）

每文件夹在 `folder_state` 表存的水位元数据 `(account, folder, uid_validity, max_uid, last_sync_at)`。Sync 时用 `UIDSEARCH UID <max_uid+1>:*` 取新增邮件 UID——RFC 3501 推荐的增量方式。`max_uid = 0` 表示首次 sync，等价全量（`UIDSEARCH UID 1:*`）。

### UIDVALIDITY 变更

IMAP 文件夹重建（邮件被 server 端批量删除 / 索引重建）时 `UIDVALIDITY` 字段变化，旧 UID 被复用为不同邮件。**每次 sync 前必须 SELECT 拿当前 UIDVALIDITY 与本地比对**，不一致则清空该 folder 的水位与 envelope，回退到全量 SELECT。RFC 3501 §2.3.1.1 强制。

### Staleness

`folder_state.last_sync_at` 距今的时长。默认 `mail list` 若任一目标 folder staleness > **15 分钟**（写死，无 flag），自动触发一次 sync 再查本地。`--sync` flag 强制立即 sync，无视 staleness。阈值不暴露为配置项。

### flags 缓存语义

envelope 的 `flags` 字段是 **sync 时刻的快照**。用户在 web 端 / 其他客户端改 flags 后，本地缓存最坏 15 分钟滞后（直到下次 sync）。`mail list --unread` 反映 sync 时的状态——明确边界，可接受。**不做实时 flags 重拉**（破坏"零网络 list"目标）。

### Ghost Envelope（幽灵邮件）

Server 端被删除 / 跨文件夹移动的邮件，本地 envelope 仍留着（K1 清理策略：sync 只追加不删除）。默认 `mail list --limit 20` 按日期排序，幽灵邮件通常已被新邮件挤出 limit，不影响日常体感。可显式 `mail cache gc` 清理（见 [M007](docs/adr/M007-mail-cache-gc.md)）：服务端对账后删除无主 envelope，并推进对账成功文件夹的水位。

### Server reconciliation（服务端对账）

`mail cache gc` 判定幽灵的方式：连 IMAP，对每个文件夹 SELECT 读当前 `uid_validity` 与消息集，与本地 envelope / 水位比对，删除 server 端已不存在的 UID。`UIDVALIDITY` 已变更的文件夹**跳过删除**（UID 被复用，误删会毁掉有效数据）。对账成功的文件夹水位同步推进到 server 当前值，避免下次增量 sync 反复检索已删 UID。

### Mail search --cached（本地缓存搜索）

`mail search --query Q --cached` 走本地 envelope 缓存而非 IMAP（见 [M006](docs/adr/M006-mail-search-cached.md)）：复用与跨模块 `search` 一致的匹配语义（`email_cache::SEARCH_COLUMNS` = subject/from/to，token-OR、大小写不敏感 GLOB，谓词由 [`LocalSearch::where_clause`](docs/adr/S008-searchable-declares-spec.md) 单点提供）。默认 `mail search` 仍走 IMAP `SEARCH TEXT`（覆盖 body/header 全字段）。`--cached` 沿袭 `mail list` 的 staleness 同步：文件夹 stale > 15 分钟先同步再查本地；输出为类型化记录（uid 数字 / unread 布尔）。

### Search 默认不走缓存

`mail search --query Q` 默认仍走 IMAP 直连（`SEARCH TEXT "Q"`），不读本地缓存。原因：IMAP SEARCH 支持 subject + body + header 多字段搜索；本地缓存仅能搜 subject/from/to，语义不对等。需要本地快路径时用 `--cached`（见上）。与 `mail list` 的默认行为不对称，文档中明确。

### Read 不走缓存

`mail read <uid>` 走 IMAP 直连 `BODY[]` 拉完整邮件。原因：完整邮件含附件 / multipart，本地不缓存。Envelope 缓存仅服务 list 场景。

### Send / Login 不走缓存

`mail send` / `mail login` 与缓存无关，按需走 SMTP / keyring。

### 连接池与并发

固定大小 IMAP session 池（M=4）+ `tokio::Semaphore` 分发到 N 个文件夹。每次 sync 启动时建 4 个 IMAP session（共享 keyring 密码），文件夹 sync 抢占信号量、复用空闲 session。降低 TLS 握手 + IMAP LOGIN 开销，同时避免触发服务器并发连接 ban。4 是经验值，不通过 flag / config 暴露。

### 数据库 Schema

```
envelopes(
    account    TEXT NOT NULL,
    folder     TEXT NOT NULL,
    uid        INTEGER NOT NULL,
    date       TEXT NOT NULL,        -- RFC3339 UTC
    from_addr  TEXT NOT NULL,        -- mailbox@host
    subject    TEXT NOT NULL,        -- decoded MIME
    flags      TEXT NOT NULL,        -- IMAP flags space-separated
    message_id TEXT,                 -- RFC 5322 Message-ID header (nullable)
    size       INTEGER,              -- RFC822.SIZE in bytes (nullable)
    to_addr    TEXT,                 -- first To recipient mailbox@host (nullable)
    fetched_at TEXT NOT NULL,        -- RFC3339 UTC
    PRIMARY KEY (account, folder, uid)
)
CREATE INDEX ix_envelopes_account_date ON envelopes(account, date DESC);

folder_state(
    account       TEXT NOT NULL,
    folder        TEXT NOT NULL,
    uid_validity  INTEGER NOT NULL,
    max_uid       INTEGER NOT NULL DEFAULT 0,
    last_sync_at  TEXT NOT NULL,    -- RFC3339 UTC
    PRIMARY KEY (account, folder)
)
```

### 与 Timeline 的边界

mail_cache.db **独立**于 timeline.db，不跨数据库 JOIN。Timeline 的 mail provider（`fetch_for_timeline`）仍走 IMAP 直连 `SINCE <date>` 拉窗口内邮件（与本缓存层正交）。两个本地存储层服务于不同目标：

- **mail_cache.db**：agent 调用 `mail list` 时的快速响应层（envelope 摘要）。
- **timeline.db**：跨模块事件聚合层（envelope → Timeline event 投影）。

未来可选：将 mail_cache 投影到 Timeline 的 `MailProvider`（避免 `fetch_for_timeline` 重连 server）。不在本 ADR 范围。

---

## Cal Cache

> `cal` 模块的本地事件缓存层。独立于 Timeline.db。
> 决策见 ADR [C004](docs/adr/C004-cal-event-cache.md)。

### Cal Cache

`cal` 模块的本地事件缓存层。位置 `~/.config/everyday/cal-cache.db`。目的：让 `cal list` 与 `cal` 的 search provider 默认查本地，与其余六个 search provider 的"本地优先"语义一致。此前 `cal` 是唯一每次调用都实拉 CalDAV 的远程重模块。

### 快照替换

缓存按日历**整体替换**（delete-then-insert），而非追加。理由：日历事件是**可变状态**——会被改期、取消、重命名，因此一条陈旧行不是噪音而是**错误信息**（它显示一个已不存在的会议）。这与 mail 缓存的 K1 追加策略**语义相反**，与 Timeline 对日历采用的 window-refresh 模式同构。

### 事件身份

`(account, calendar_href, uid)` 复合主键。用 iCalendar 的 `UID` 而非 `href`：`cal add` 生成的资源文件名带纳秒时间戳，同一事件重新 PUT 会换 `href`，而 `UID` 稳定。以 `href` 为主键会在每次编辑时产生幽灵行。服务端未提供 `UID` 时回退到 `href`。

### Staleness

`cal_state.last_sync_at` 距今的时长。超过 **15 分钟**（写死，不进配置，沿用 mail 的纪律）即视为陈旧，触发一次**惰性**刷新。取该账户**最旧**日历的水位作为判定。从未同步过的账户恒为陈旧。

刷新失败时**沿用旧快照**而非报错——日历场景下，陈旧数据优于无数据。

### 缓存可见性（`stale`）

由于 `cal` 命中可能来自陈旧快照，`everyday search --json` 的每条命中带 `stale` 字段（见 [F020](docs/adr/F020-hit-staleness.md)）。该字段描述**快照**而非实体自身的时间。

### 无 gc

mail 需要 `gc` 是因为追加策略会产生幽灵行；快照替换结构上不产生幽灵行，因此没有 gc 的对象。将来若改为 ETag / sync-token 增量更新，幽灵行才可能出现，届时需补 gc。

### 与 Timeline / Sync 的边界

- **与 Timeline**：`cal` 的 timeline provider 经由同一缓存读取，因此缓存陈旧时 timeline 也可能滞后，直到下次刷新。
- **与 WebDAV Sync**：`cal-cache.db` **不同步**。它是设备本地的可再生派生物，与其他派生缓存（mail_cache / rss-items / timeline）同一处理。

---

## RSS（订阅聚合）

> RSS/Atom 订阅模块。设计决策见 [`docs/adr/F008`](docs/adr/F008-rss-module.md)（2026-08-19 amendment：digest 摘要列 + `--since`、fetch 双入口、订阅存储纠正）。

### Feed（订阅源）
`[[rss.feeds]]` 中的一条订阅（`name` / `url` / `category` 可空）。订阅列表是用户状态，存于 config.toml；RSS 无凭据（AuthStrategy::None）。

### Digest（聚合摘要）
跨 feed 的聚合浏览视图（`everyday rss digest`）。默认读本地条目缓存（毫秒级）；`--fresh` 实时抓取并更新缓存；表空或过滤后无结果时回退实时抓取。支持可选时间窗（`--since`，时长语法 `30m|7d`，按 `published` 过滤）：有时间窗时无 published 的条目剔除，无时间窗时保留（排末位）。每行含作者提供的摘要（summary）。

### Fetch（单源抓取）
单源抓取动作（`everyday rss fetch`），双入口：
- `--name N`：从订阅列表解析 URL 抓取，写条目缓存（等价 daemon 单源拉取）。
- 裸 URL（位置参数）：stateless 调试——任意 URL 直接抓取解析，不查订阅列表、不写缓存。

### RSS item cache（条目缓存）
`rss-items.db` 的 `rss_items` 表（guid 主键）。写入者：`digest` / `fetch --name` / daemon 周期拉取；读者：`digest`（默认路径）与 `search`。无 staleness 阈值——新鲜度由 daemon（常驻时）与 `--fresh`（手动时）负责，查询路径零网络。

---

## WebDAV 设备同步

> 跨设备文件级同步层。决策见 [`docs/adr/D001`](docs/adr/D001-webdav-file-sync.md) [`D002`](docs/adr/D002-snapshot-hash-state.md) [`D003`](docs/adr/D003-auto-sync-cli-boundary.md)。

### Sync（设备同步）
`everyday sync` 命令实现的跨设备**文件级**同步：将本机数据文件与 WebDAV 服务器双向对齐。与 Timeline 的 `sync`（provider 拉取事件写日志）**同名不同义**——后者是"源 → 本地"增量事件拉取；Sync 是"本地数据文件快照上传/下载"。共同点：显式命令触发，查询路径永不自动触发（延续 L005 精神）。

### 同步范围（Sync Scope）
参与同步的 5 个文件：`bookmark-<account>.db` / `memory.db` / `note-<account>.db` / `todo-<account>.db` 与 `config.toml`。派生缓存（mail_cache.db / rss-items.db / timeline.db / ops-log.db）**不参与**——可从源端重建，同步只会制造冲突。

### WebDAV 目标（WebDAV Target）
RFC 4918 WebDAV 服务器上的远程目录（默认坚果云 `dav.jianguoyun.com`）。账户结构 `[[webdav.accounts]]`（name / url / username），应用密码存 keyring（`everyday/webdav/<account>`），config 只存地址与用户名。

### 快照（Snapshot）
推送前用 `VACUUM INTO` 从 SQLite 库生成的一致副本（自动合并 WAL 中未 checkpoint 的数据）。因为 sqlx 默认 WAL journal mode，直接 COPY `.db` 会漏数据。快照是网络传输单元。

### 冲突副本（Conflict Copy）
文件级 LWW 仲裁中败北一方的完整备份，命名 `xxx.conflict-<UTC时间戳>.db`。保留在本地**并上传到远程**——是"被覆盖数据"的唯一恢复来源。

### sync-state
本地 `sync-state.json`，记录每个同步文件的本地/服务器内容 hash，驱动变更检测。不参与同步；损坏用 `--force` 全量重传重建。

---

## Daemon（常驻同步）

> 常驻进程周期自动拉取层。设计决策见 [`docs/adr/F016`](docs/adr/F016-daemon-sync-scheduler.md)。

### Daemon（常驻进程）
`everyday daemon run` 启动的长期运行进程，作为**唯一允许周期性自动拉取**的角色，持续把各网络源数据拉进本地缓存（timeline.db / mail_cache.db / rss-items.db），使查询随时拿到新鲜数据。查询语义不因其运行与否而改变——[L005](docs/adr/L005-no-auto-sync.md) 的"查询永不自动同步"铁律无例外。

### Sync Cycle（同步周期）
daemon 每个周期的完整动作序列：timeline 事件拉取 + mail 缓存全文件夹同步 + rss 缓存拉取，顺序执行，全部结束后再等待配置的间隔。与 `timeline sync`（显式事件拉取）、WebDAV `sync`（文件级双向同步）、`mail list` staleness（查询时隐式触发）**四词同族不同义**——仅 daemon 是自动周期性触发。

### State file（状态文件）
`daemon-state.json`，daemon 的运行状态记录：pid / running / enabled / interval / 各周期时间 / 各源最近结果。`daemon status` 读它并探测 pid 存活来判定"运行中"。daemon 退出时保留文件并写入 final 状态（供回看"上次同步到几点"）。

## Task（用户自定义任务）

> 用户自定义命令的配置与执行层。设计决策见 [`docs/adr/F017`](docs/adr/F017-task-module.md)。

### Task（任务）
用户在 `config.toml` 的 `[tasks.<name>]` 段定义的可执行命令，供 `everyday task run` 手动执行，或由 daemon 调度循环按 cron 表达式自动执行。由 `command`（可执行文件或路径，必填）+ `args`（参数串，可选）构成，**不经 shell 解释**——`command` 直接作为可执行文件启动，`args` 按空白拆分为参数向量。任务名须匹配 `^[A-Za-z0-9][A-Za-z0-9_-]*$`。

### 参数拆分（Arg Splitting）
`args` 与运行时的 extra args 均按空白拆分为 argv，无引号语义——单个参数内含空格无法表达（v1 已知限制）。**无 shell 意味着无注入面**：配置里写的参数就是最终 argv。

### Extra Args（追加参数）
`task run <name> -- extra...` 传入的参数。仅当任务 `allow_extra_args=true` 时追加到配置 args 之后；否则拒绝执行。

### 超时（Timeout）
任务的执行时限，默认 60 秒，`0` = 无超时。超时后杀死整棵进程树并记为 `timeout`；everyday 自身退出码用 124（类 `timeout(1)` 惯例）供调用方识别。

### 捕获输出（Capture Output）
`capture_output=true` 时，手动 `task run` 的 stdout/stderr **分列**持久化到执行记录（每流上限 64KiB，超出截断并标记）；文本模式同时实时透传。`--json` 模式只捕获不回声，捕获记录按 UTF-8 解码、GBK 兜底，避免 Windows 命令（如 `ipconfig`）的 GBK 输出在 JSON 里乱码。**定时执行无条件捕获**——无人观看终端时，输出只有落库才可事后观测。

### 执行记录（Task Run）
一次任务执行的不可变记录，存 `~/.config/everyday/task.db`：日期序号 id（前缀 `tk`，见 [R021](docs/adr/R021-date-sequence-id.md)）、任务名、命令与参数（JSON 数组）、实际工作目录、状态（success/failed/timeout）、退出码（超时为空）、时长、捕获输出（可空）。`task history` 查询。

### 调度（Schedule）
任务的可选 cron 表达式（标准 5 段：分 时 日 月 周，本地时区）。配置了 `schedule` 的任务由 daemon 自动执行；未配置则仅手动。cron 语法在 `task add` 与配置加载时校验。

### 调度循环（Scheduler Loop）
daemon 内独立于同步周期的循环（同步周期见 F016），约每 30 秒检查一次 cron 到期任务。**不积压**：daemon 关机期间错过的窗口不补跑，每轮至多执行一次，下次触发时刻从当前时刻向后滚动。执行精度受循环节拍限制（到期后约 30 秒内触发）。

### 与 Timeline 的边界
Task 执行记录是独立于 Timeline 的本地动作日志，v1 不产生 Timeline 事件。Timeline 聚合外部来源（邮件/日历/RSS 等）的"发生事件"；task 执行是本地命令动作，无跨来源同步需求。

---

## MCP

> AI agent 通过 Model Context Protocol 调用 everyday 能力的协议暴露层。
> 设计决策见 [F014](docs/adr/F014-mcp-module.md)。

### MCP（Model Context Protocol）
AI agent（Claude Code / CodeBuddy / Cursor 等，扮演 **MCP Client**）与 everyday（扮演 **MCP Server**）之间的开放协议。everyday 以 `everyday mcp serve` 作为 server，经 stdio 传输为 agent 提供工具调用。属 F012 预留的"新前端"（REPL / API 层）的一种协议形态。

### MCP Client
MCP 调用方——配置了 everyday 作为 server 的 AI agent。发起 `tools/list` / `tools/call` 请求。

### MCP Tool
MCP 协议中的可调用函数单元。每个 MCP tool 是 everyday 一个 (module, action) 命令面的**协议投影**。

### Protocol projection（协议投影）
把一个 (module, action) 的命令面投影为一个 MCP tool：tool 名 = `<module>_<action>`，参数 schema 由 `module_arg_spec` 数据驱动生成（与 CLI 共享单一事实来源，永不漂移），输出为该 action 的 JSON 渲染。与 Timeline 的"事件投影"（事件 → 视图）**不同义**——此处是"命令面 → 协议面"的映射。

### Server session（服务会话）
一次 `mcp serve` 的运行：stdio server 建立 → client `initialize` → 零次或多次 `tools/call` → stdin EOF 退出。一次会话内复用同一个 ModuleRegistry；tool 调用**串行**执行（模块假定单次调用生命周期）。
