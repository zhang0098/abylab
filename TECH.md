**中文** · [English](TECH.en.md)

# abylab 技术说明

这份文档讲内部行为,日常使用不需要读;安装看 [README.md](README.md),命令、按键和
体积数字在 [abylab.ai](https://abylab.ai/)。

## 输入、回合与后台任务的可靠性

宿主输入使用稳定 `input_id`。普通提示、队列和插话先写入工作区/会话隔离的队列，
新会话先提交可恢复的空 checkpoint，保证首次输入入队后崩溃仍能恢复。
用户消息的 `Item::Message.id` 随会话 checkpoint 原子提交，再删除队列副本并发送
`QueueClaimed` / `SteerAdmitted`。队列格式升级为 v3；v1/v2 在持有会话写锁时迁移并
落盘 ID，之后才允许投递。恢复按已提交 ID 去重，剩余输入保持 held；旧会话快照仍为 v2。
队列替换、删除和新建目录同步父目录。没有可用会话 writer 时拒绝接收新输入。
`home=None` 的嵌入式宿主不保存独立队列，只保留会话自身的持久化保证。

`driver/inbox.rs` 独占输入交接状态，`driver/persistence.rs` 独占会话 writer。
各自通过有界通道将阻塞操作串行交给专用线程，并异步等待提交结果。取消不会撤回已接受
的提交；提交完成前不允许模型请求或工具副作用，切换/退出会等待屏障并释放写锁。
未进入会话的插话在回合结束时从 SDK 内存 inbox 撤回，才恢复为可编辑队列行；已经进入
内存历史但尚未成功提交的输入保持不可编辑，避免同一 ID 对应不同内容。

`TurnEnd` 一次携带 session、turn、`TurnStatus`、错误原因和本回合全部请求的已知累计用量，`unknown_requests` 标记缺失或不一致的用量。
TUI 与 `ask` 直接复用 backend 的语义事件；`ask` 按会话/回合过滤事件，不再使用 200 ms
补读错误窗口。队列快照保留 session_id，界面拒绝其它会话的快照。
TUI 的 `queue_view.rs` 管理乐观行、插话确认和 cell 索引；`attachment_loader.rs` 管理
后台附件请求、取消和草稿版本，执行及持久化状态由 backend 持有。

`close_agent` 关闭已结束的直接子代理；宿主也可调用 `Subagents::close`。
关闭释放会话和工具，保留最多 16 KiB 的结果摘要供 `get` / `wait_agent` 重复读取，摘要
仅在当前进程中保留。归档代理不再接收消息，也不占 64 个 resident agent 配额。
必须先关闭后代，运行中、有未决工具或需要恢复的代理不能关闭。切换会话后自动归档旧树
的已结束叶子；旧后台任务继续运行，完成后再回收。8 个并发任务上限保持不变。

图片文件和剪贴板读取使用一个后台工作器，最多 8 个待处理请求和一个排队完成结果。
Unix 上以非阻塞方式打开路径，再检查打开后的文件为普通文件；读入过程限制 32 MiB，
暂存仍限制 8 张、总计 32 MiB。剪贴板每个候选命令最多运行 3 秒，输出按块限量，
超时或取消会终止并回收进程组。编辑/清空草稿或切换会话会使旧结果失效；Esc 可取消加载。
Linux 使用 wl-paste/xclip，macOS 使用隔离临时目录中的 osascript 输出，结束后清理。

## DeepSeek 网络协议

主对话保持原生 Messages：`/anthropic/v1/messages`，`x-api-key`，流式 SSE。
`web_search` 直接调用 DeepSeek Search API，`web_fetch` 直接调用 Fetch API。
两者共用独立于主对话的 API 前缀，不再提供辅助 Messages 搜索模式。

`settings.json` 可增量加入以下配置（其余偏好无需删除；不要把 key 放进去）：

```json
{
  "web": {
    "api_base_url": "https://api.deepseek.com/v1/tools",
    "summary_max_chars": 800,
    "search_timeout_secs": 60,
    "fetch_timeout_secs": 30,
    "max_retries": 2,
    "requests_per_second": 5,
    "send_original_question": true
  },
  "messages": {
    "stream_idle_timeout_secs": 300,
    "files": { "enabled": true }
  }
}
```

网络配置无效会拒绝启动，不静默回退到官方地址。命令行覆盖不回写偏好。
`--base-url` 只控制主对话；`--web-api-base-url` 覆盖完整 Search / Fetch 前缀，
只追加 `/search` 或 `/fetch`。两个端点配置互相独立。
旧的 `--search-provider`、`--search-base-url` 参数已移除，使用时会报告迁移提示。
宿主读取已有设置时忽略 `web.search_provider` 和 `web.messages_search`，其余网络字段仍严格校验；
保存偏好时只写入现有字段。SDK 的 `WebConfig` 已移除这两个字段。
新建、恢复、`ask`、子代理共享这套配置；换 key 后新调用
更换两个联网工具，已经运行的子代理保留自己的凭据快照。

- `web_search` 保持 `queries`（1–4 条）的工具接口：完全相同的查询去重，查询并发执行，
  按查询顺序轮流合并、按 URL 去重，默认最多 8 个来源。一条失败会取消并收齐其它请求。
  请求为 `{query,count,need_content:false,ori_question?}`；query 最多 128 个 Unicode
  字符，原始用户问题压平空白后取前 128 字符，不用系统提示、工具提醒替代。可以关闭发送原问题。
  模型优先读取来源的 `summary`，缺失或仅含空白时回退到 `snippet`。摘要压平空白，按
  `web.summary_max_chars` 限制为默认 800 个 Unicode 字符（包含截断标记 `…`）；
  工具结果元数据保存处理后的摘要及原始 snippet，便于会话回放。
- `web_fetch` 发送 `{url}`，返回标题与 Markdown；只接受不含用户凭据的 HTTP(S) URL，
  不伪造重定向最终地址。两种工具都标明外部内容不可信、要求引用来源；输出默认上限 64 KiB。
- 工具 API 只使用 Bearer 认证，和主对话 Messages 的头分离；搜索和抓取都不跟随 HTTP 重定向，避免泄漏 key。
  408、429、5xx 和连接失败有限重试，尊重 `Retry-After`；402 是额度不足，Fetch 的 403 是
  抓取策略拒绝，404 是无可用内容，其它 4xx 不重试。空搜索结果是成功。没有自动跨提供商回退。
  Fetch 的 404 可能来自目标网页不可用、站点禁止抓取、不支持的内容类型或无法提取正文，
  不能仅凭它判断 `web.api_base_url` 配错。先检查目标 URL，或换一个来源；
  抓取失败提示会显示目标 URL，查询参数和片段替换为 `[REDACTED]`，避免暴露访问令牌。
  `https://api.deepseek.com/v1/tools/fetch` 是[官方文档](https://api-docs.deepseek.com/zh-cn/guides/search/)中的抓取地址。
- 直连 Search / Fetch 各自限速，默认每秒 5 次；同一宿主及子代理共用限速器，重试也经过限速。
  跨进程不能协调账号配额，仍可能收到 429。每次辅助 HTTP 尝试先记账、经过持久化屏障，
  才发出去；重试和上传都消耗本轮请求预算。直连工具没有 token 用量，不把它伪装成零 token。
  搜索和抓取的费用取决于账号与服务端规则，不根据客户端名称承诺免费。

图片默认先通过 Files API 上传，使用 `files-api-2025-04-14`。缓存按客户端凭据和端点隔离，
同一图片哈希复用 file id；默认寿命 7 天，提前 1 小时刷新。恢复进程或换 key 会重新上传。
持久化历史一直保留原始图片；上传暂时不可用或引用失效时，可在 20 MiB 内联上限内回退一次。
鉴权、额度、取消、预算、落盘失败不回退。默认原始图片总量上限 128 MiB、最多 600 张；
宿主输入预算仍然生效，不会因上传自动放宽。`messages.files.enabled=false` 禁用上传。

已知 `deepseek-flash` 支持图片和会话内系统/工具追加；`deepseek-v4-pro` 为文本模型，
两者窗口均为 1,000,000 token。未知模型不猜能力。支持时保留原始前缀，把系统提示更新和
新增工具放在用户/工具结果之后、下一个 assistant 之前，工具变更发送
`mid-conversation-tool-changes-2026-07-01`。工作区指令更新仍是 user 权限，不升级为 system。
工具删除、定义替换、初始工具为空、历史已压缩或模型不支持时，使用完整当前配置。
配置变更记录在请求账本，可随会话恢复；未变更的配置不重复存。快照仍是 v2，日志仍是 v1，
新增可选字段允许读取旧会话；恢复不会重新执行已完成工具。

## 工作区指令

第一次向模型发请求之前，abylab 会先读 `$ABYLAB_HOME/AGENTS.md`（默认
`~/.abylab/AGENTS.md`），再从最近的 Git 根目录一路往下读到启动工作区。目录
里没有 `.git` 标记时，就只搜工作区自己。Git 目录和 worktree 的 `.git` 文件
都算数。

每个目录按顺序读 `AGENTS.md`、`CLAUDE.md`、`AGENTS.local.md`、
`CLAUDE.local.md`。只要文件在就会被考虑；同一目录里裁剪后内容完全一样的
只收一份。目录越具体，指令优先级越高。Linux 上文件名区分大小写。

指令以 user 上下文发送，排在 system、developer 和直接用户指令之下。合并后
的上下文上限 64 KiB：优先留下更具体的文件，实在放不下就在 UTF-8 边界截断
最后一个。超过 1 MiB 的文件直接跳过。读取出错、缺失、截断都会报告；文件
不存在就安静跳过。

新会话和恢复的会话都会重新从磁盘加载。子代理继承父级已加载的基线，历史压缩
也会留着它。这条基线是运行时的请求前缀：不会变成用户记录条目，也不会变成
会话标题。abylab 只加载启动目录链；改完指令，新开会话或恢复当前会话就能
重新加载。

## 技能

技能是用户自己写的指令文档，只从当前工作区扫：`<workspace>/.agents/skills/`。工作区是
唯一的来源 —— 技能跟着项目走，跨项目不会串味，aby 主目录里不放技能。

每个技能要么是 `<名字>.md`，要么是 `<名字>/SKILL.md`；文件名（目录形式取目录名）
就是技能名，必须是 1-64 个 `[A-Za-z0-9-_]` 且以字母或数字开头。开头可选的 `---`
块是前置元数据，认 `name`、`description`、`input-hint` 三个键（别的键留着不读，
比如 `tools:`），缺 `description` 时取正文第一行（去掉 markdown 前缀）。前置元数据
只解析到够用为止：单行 `key: value`，外加 YAML 的块标量 `>` / `>-` / `|` / `|-`
—— 长描述通常就是那么写的，`>-` 会被折成一行，而不是当成字面的 `>-`。

正文上限 64 KiB（和 AGENTS.md 基线的上下文预算同一个数）：超出就按字符边界截断，
末尾追加一行 `[Truncated: …]`，并在界面上报一次 warning —— 技能照旧可用，作者和
模型都看得见末尾被切过。名字非法、一个工作区超过 128 个、同一个名字出现两份则
分别跳过并报出原因。没有结尾 `---` 的前置元数据整篇当正文，文档不会因为作者写错
而消失。

只扫 `.agents/skills/` 这一层：非 `.md` 文件、点开头的文件或目录、没有 `SKILL.md` 的
子目录都不算技能，也不会往下递归。同一个名字出现两份时，路径排序靠前的生效，
另一个报成重复。

技能在驱动启动时扫一次，整场会话共用这份快照：`/skill` 的清单和候选、`skill` 工具
和 `/名字` 的注入读的都是它。加了新文件要重开会话才生效。

行为：

- `/名字 [参数]` 照常当提示词发出，驱动在提示词进来的那个位置把正文注入：消息先是
  用户打的那行原文，然后一段 `<system-reminder>`（技能名、文件路径、参数说明，并
  声明技能不覆盖 system、developer 和直接用户指令），再是正文。会话标题取这行消息
  的第一行，所以恢复会话时看到的仍是那行命令，而不是整篇正文。
- 正文是普通用户消息：跟着历史一起压缩，一起存进快照。
- 请求前缀里带一条技能索引（名字 + 描述，最多 32 条），和 AGENTS.md 基线一样每轮
  都发。模型据此知道有哪些技能，能用 `skill` 工具按需取正文（不带参数时列出全部）。
  子代理继承父级的请求前缀和 `skill` 工具，所以子代理看到的技能集和父级一致。
- `skill` 工具只读 discovery 已经读进内存的文本，任何权限预设下都不弹审批。
- 内置命令的优先级不变：`//`、`/usr/bin` 这类带斜杠的行不会被当成技能；和内置
  同名的技能也不会顶掉内置 —— 手打 `/<名字>` 走的是内置，要跑同名技能就用
  `/skill <名字> [参数]`，它把名字解析出来后照样发 `/<名字> [参数]`。
- 技能不进 `/` 菜单：那一列只有内置命令。技能是用户随手命名的，一份任意长的
  技能表会把内置命令埋掉，所以技能只在 `/skill` 下出现。
- `/skill` 这一条命令就是入口，没有单独的列表命令：打一个空格，候选行就是全部技能
  （名字、参数提示、描述），继续打字按前缀过滤，Tab 只补全不发出。声明了
  `input-hint` 的技能选中后只补全成 `/skill <名字> `，参数留给你打；没声明参数的
  技能选中即发出。

工作区里没有技能时，`/skill` 不带参数就给出 `.agents/skills/` 的位置；一个技能都
没有也不会注册 `skill` 工具，不白付一份工具定义的开销。

## 上下文压缩

长会话会被压掉，而不是直接失败，行为对齐 harness 的 `dsh-compaction-basic`
（到窗口 80% 就压，最新 16% 原样留着）：

- 已知模型使用能力表中的窗口；`ABY_CONTEXT_WINDOW=<tokens>` 显式覆盖。
  未知路由仍需提供窗口，否则只做手动或溢出压缩。
- 策略在**每一次模型请求**时都会问一遍，而不是只在回合之间
  （`abycore::AgentHooks::view_request`），所以一个很长的回合在步骤之间也会
  被压缩。agent 发问，abylab 决策，SDK 负责总结并换上新的视图。
- 估计值到窗口的 `ABY_COMPACT_AT` 时，abylab 先把旧的工具结果一个个裁到
  `ABY_PRUNE_TOOL_OUTPUT` 字节。光靠裁就能回到阈值以下的话，根本不发模型
  调用；否则就把最老的安全区间总结掉，最新的 `ABY_KEEP_RECENT` 原样留着。
  总结基于当前可见的历史，包括已有的 checkpoint 和裁过的输出。反复压缩会把
  旧 checkpoint 合并起来，而不是一层层叠上去。自动总结调用共用本轮的取消和
  请求预算，也要守总结输出上限；它自己是一次普通请求，所以由传输层超时兜底。
- 提供商确认的上下文溢出（`context_length_exceeded`，或 abycore 自己的输入
  预算拒绝）不会结束回合：abylab 会硬压——只留当前回合——然后重试同一个
  回合。只有这一步也失败，错误才会冒出来，并指向 `/compact` 和 `/new`。
- `/compact` 想压就压，低于阈值也行。Esc 一样能取消手动压缩和溢出压缩。视图
  变更先落盘，再显示成功。
- 持久化记录永远不会被改写：压缩记录只在**请求视图**里遮住某个区间，会话
  JSONL、`/resume` 重放和原始条目都是完整的。SDK 会拒绝把工具调用和它的
  结果、或者已有 checkpoint 劈开的区间；被截断的总结、工具调用回复，以及
  没让当前视图变小的总结，也都会被拒。普通总结失败就保持视图不变；取消、
  超时（请求自己到点）、请求预算耗尽则会停掉本轮。自动视图变更会在下一次模型
  请求前过一遍持久化屏障。

默认值：`ABY_COMPACT_AT=0.8`、`ABY_KEEP_RECENT=0.16`、
`ABY_PRUNE_TOOL_OUTPUT=4096`，总结输出上限 8192 token。压力优先用提供商给的
有效测量值，没有就按每 token 3 字节估。视图一变，旧测量就作废；恢复一个已经
压过的会话时，会保守地等新测量。

时间上的限制只有一条：`ABY_TOOL_TIMEOUT`（默认 60 秒），而且它只是**自己没声明预算的
工具调用**的兜底。

没有回合级的时限。回合不在 DeepSeek 那边——API 只看到一条条无状态请求，工具在本地跑，
所以「这个回合跑了多久」从来不是它的规则，也不是我们的规则：harness 的 agent loop 对
单个步骤没有任何时限，abylab 同样不设。真正会卡住的地方各有其主：

- 每条请求归传输层管：连接 15 秒、首字节 120 秒、流空闲 300 秒（`ClientConfig`）。
  提供商那侧顶多影响**单条请求**——`max_tokens` 截断（而且这个数是我们发过去的）、
  429 的 `Retry-After`、5xx，网关也可能掐断某条流；这些都会落成一次请求失败，再由
  `ABY_AUTO_CONTINUE` 在同一回合里续跑。
- 每个工具调用归它自己的预算管：`bash` 带上 `timeoutMs` 就以它为准（`bash_max_timeout`
  封顶，默认 600 秒），前台委派子代理和 `wait_agent` 干脆没有计时——子回合自己会结束，
  等它就是了。没声明预算的工具（`read`/`write`/`edit` 这类）用 `ABY_TOOL_TIMEOUT`。
- 跑飞的循环归 `ABY_MAX_REQUESTS`／`ABY_MAX_TOOL_CALLS`（默认各 1000，0 表示不限）管。
- 用户随时可以 Esc：它同时中断执行和续跑等待。

工具调用到点会先被请求停止、再用它自己的 `cleanup_grace` 收尾，结果作为一条工具错误交回
模型（写明被中止、结果未核实），回合继续往下走——harness 的 `dsh-tool-call-timeout-policy`
同样是回一条错误结果，而不是让回合失败。请求或工具各自到点时，会等待 1 秒再在同一回合内
自动续跑；它与请求／工具预算耗尽、临时网络错误共用 `ABY_AUTO_CONTINUE` 次数（默认 3，
设为 0 则不自动续跑）。已完成的工具结果会保留；执行中被截断的工具会标记为“结果未核实，
重复执行前先检查”，不会自动重放。次数用尽才报错，错误会列出当前环境变量值，继续输入仍可
续跑。（这些预算和时限是 abylab 自己的兜底，不是 DeepSeek 的限制 —— 用量照常计费。）

宿主如果需要「一个再也不动的回合自己失败」，abycore 仍提供这道窗口
（`RunOptions::timeout: Option<Duration>`，`TurnLimits::run_timeout`），语义是**毫无进展**
的间隔：没有字节到达、没有请求或工具收尾、没有提交的步骤，每读到一个流块、每次提交工具
结果都会把计时归零。abylab 自己的界面不设它——离开座位十分钟不该把权限询问憋成报错。

序列化输入另有 4 MiB 上限。字节估算不保证是上界。


## 会话持久化

abycore 给每个会话在共享存储里存一份 JSONL 日志，按工作区 slug 分目录：

```
~/.abylab/sessions/<workspace-slug>/<id>/session.jsonl
#   header + title + snapshot 行 · slug：/home/x/proj → --home-x-proj--
```

- 日志在第一个 checkpoint 时创建；每次追加都 fsync，追加失败就回滚——不会
  留下半行数据。
- `--session-id <id>` 会重放存下来的历史，没跑完的回合等你下一条消息继续。
  挂起的工具调用在那条消息发出前会被结算成“未核实”错误，不会重放。
- `/resume` 列出当前工作区存过的会话（新的在前）。列举是纯读操作，走驱动的
  查询侧通道：回合跑着也能立刻弹出选择器；真正载入（`session/load`）要等这一轮
  结束。`/model` 的实时模型列表（`/models` 请求）走同一条通道，所以回合中也能
  立刻补全选择器。
- `session.lock` 上有一把非阻塞 `flock`，保证同一时间只有一个写入者。
- `/delete` 永久删除当前会话：驱动先放下写入器，再经 `SessionStore::delete`（同样先拿
  `session.lock`，所以另一个进程正在写的会话会被拒绝）删掉整个会话目录；队列文件
  （`$ABYLAB_HOME/queued/…`）一并清掉，然后驱动另铸一个会话 id 绑定新会话——旧日志
  不会被下一条消息复活。

运行中改权限或 API key，会保留父级的运行时身份、收件箱和会话写入器。已有的
子代理继续用它们被委托的凭据和权限。子代理回调有自己的压缩和重复提醒状态，
用配置里的请求/工具/时间限额；切换会话后就不再持有父级的会话写入器。退出时
会先等子代理收尾，再关掉本地工具。宿主的目标变更和最终运行状态（包括
incomplete/错误退出）都会在对外公布结算状态之前存好。

## 目标轮次

每个会话一个持久目标，默认不限轮数，仅在显式指定时限制：

- `/goal <目标>` 创建目标，并且当场用掉第 1 轮。`/goal @<n> <目标>` 设置总轮数
  配额（正整数，没有 100 轮硬上限）。旧会话中保存的数字配额继续生效。
- `/goal status` 看状态；`/goal pause|resume|complete|clear` 控制它。
  `status` 和 `pause` 走运行中可处理的控制通道：查询不调用模型；暂停取消当前
  回合，待清理和保存完成后报告 paused，不必等全部轮次结束。
- `/goal @<n> resume` 将总配额设为 n 并继续；已用轮数不清零，目标 id 不变。
  `/goal rounds <n>` 只改总配额，`/goal rounds off` 取消轮数限制，二者都不自动恢复。
  配额已耗尽时裸 `/goal resume` 会给出错误提示，不会假装恢复成功。
- 每一轮就是一个用目标做种子的普通回合；模型靠调用 `update_goal` 并传
  `complete` 或 `blocked` 来结束循环（必须引用 `get_goal` 返回的 id 和
  revision，所以过期的模型覆盖不了已经前进的目标）。配额用尽会记下阻塞原因，
  并停止续跑；esc 中断时会将活动目标保存为 paused。错误会停止为 blocked，
  未完整结束的回答会停止为 paused；之后的普通消息不会自动恢复目标。
- 续跑是*你*说了算：模型用工具建的目标不会自己开跑，直到你执行
  `/goal resume`；它最初就是 paused，模型不能通过工具将其设为 active。
  恢复会话时，原来的 active 目标也会先保存为 paused，等待明确恢复。
  SDK 从不自己开回合，开回合的是这里的驱动。

## 插话（steer）

一轮正在跑的时候，你的下一条消息有两条路：排队（queue）或插话（steer）。普通 Enter
走哪条由持久化的 busy-Enter 偏好决定（`settings.json` 的 `enter` 字段，`queue` 或
`steer`），ctrl+enter 永远走另一条；空闲会话两种手势都是直接发送。这是
deepseek-harness 的 busy-Enter 偏好（`ui-conversation` 的 `resolveSubmitMode`）的
等价物，默认值也一样是 queue。偏好没有对应的斜杠命令：改它要手编 settings.json，
手打 `/enter …` 和其它未知 `/名字` 一样走技能或提示未知命令的路。

插话**不取消**任何东西：

- 消息进的是运行中 agent 的收件箱（abycore `Agent::steer_handle`）。SDK 在每次
  构建请求之前清空收件箱（也就是上一个工具批次刚结束的边界）把它当成一条 user
  消息追加进历史；如果模型本来已经收尾、没有待执行的工具调用，它会被拉回来再跑
  一步，而不是开一个新回合。
- 因此当前这一步的流式输出、已完成的工具结果都保留，`/esc` 仍然是你唯一的中断
  手段（`esc` 走的是取消 token，和插话是两条独立的通道）。
- 插话是尽力而为：错过窗口（回合在消息落地前就结束了）不算失败，它会作为下一次
  唤醒的回合投递；连运行中的回合都没有（比如还没 `/login`）时驱动回一句
  `SteerSettled{deferred}`，界面把那条例回客户端队列，回声重新带上排队底色。
- 空草稿按 ctrl+enter 会把客户端队列里的每一条按 FIFO 依次插话进去；没有正在跑的
  回合时只把队首当普通提示词发出，其余留在队列里。

插话在三段状态里看得见：按下 ctrl+enter 时气泡先带 `steering` 标记（待插话），SDK 在
边界收下它的那次 drain 会触发一次 checkpoint，驱动据此回报 `SteerAdmitted`，标记随即
消失；被拒绝或错过窗口的则回到 `queued`。还没入轮的消息整块渲染在时间线尾部
（`⏳ N 条待插话` 一段），和 harness 的 pending-steering 行一样 —— 它们属于活动输出
之后，而不是它要去打断的那一步中间；真的被收下后气泡回到自己的时间位置。

## 队列

队列在**驱动里**，不在客户端：`drive` 持有 `VecDeque<QueuedItem>`，每次变动都通过
`CtlEvent::Queue` 把整份行发出去，所以任何客户端（现在的 TUI、以后的第二个进程或
Web UI）看到的都是同一份 FIFO。行里带 `placement`：`Queued`（等当前轮次结束）或
`Steering`（已经在跑的轮次手里）。

- 投递在 `next_command` 里排顺序：**先处理已经排队的命令**（删除、编辑、新的插话），
  再清掉被轮次拿走的行（`settle_taken`），最后才把队首当成下一条提示词发出去。这样
  一条"删除"永远不会输给它要改的那一行所在的边界。
- 插话走的是另一条通道（`DriverHandle::steer`），校验会话身份后插进下一个 step 边界。
  排队、编辑、删除命令在轮次运行、等待回答、重试或压缩时也会处理并落盘；会话切换等
  常规命令仍等当前工作结束。`⌥↑` 列表里的 enter 编辑、ctrl+enter 插话、ctrl+d 删除
  都只是发命令。
- 被轮次拿走的 id 会留在墓碑集合里：客户端"先排队、再插话"的两个命令可能同时在飞，
  迟到的排队命令不能把已经投递的行重新变回排队。
- 队列是进程内存，而会话快照是持久的，所以每次变动都会写
  `$ABYLAB_HOME/queued/<session>.json`（每个会话一个文件，排空即删）。启动或
  `/resume` 读回来时行是 `held`：它们原本排在一个已经不存在的回合后面，不会替用户
  花掉；这个进程真正跑完一轮之后才解除，之后按 FIFO 放出。文件缺失、损坏或形状不对
  都只是空队列，和 `settings.json` 一个待遇。

## 卸载（`abylab --uninstall`）

`--uninstall` 是唯一的维护命令，只有命令行一个入口（没有 `/uninstall`：它要删的正是自己，
TUI 还开着没有意义；也没有单独的 `/reset` —— 清数据就是它的第一个问题）。计划分两半：数据
那半在 `data.rs`（`data::scan` / `data::wipe`），程序那半在 `uninstall.rs`
（`uninstall::scan` / `uninstall::wipe`）。

- **数据那半是白名单，不扫目录**：`settings.json`、`abylab-modes.json`、
  `.credentials.yaml`、`sessions/`、`queued/`，外加 `--session-root` 指到 home 里面的那个
  会话库（默认就是 `sessions/`，按路径去重，只列一次）。名单外的一概不动，两处会在计划里
  写明"保留"：手写的 `AGENTS.md`（abycore 从 home 读的工作区指令，是用户的文件），以及
  `--session-root` 指到 home 之外的会话库（命令只清 ABYHOME）。home 自己永远不是删除
  目标——有人把 `--session-root` 指成 home 也一样，那条路径会以"指的就是 aby 主目录"记在
  保留里。归属检查会解析 `..` 和父目录符号链接；删除使用扫描时打开的 home 目录句柄，
  防止后续替换父目录的符号链接把删除带到外部。末级符号链接只删除链接本身。
- **先测量，再照单执行**：`scan` 用 `lstat` 统计每个条目的文件数和体积（符号链接按链接
  本身算，和 `remove_dir_all` 真正会 unlink 的东西一致；单个条目最多数 `MAX_WALK` 个文件，
  超了显示 `N+`，免得一份手摆的目录把计划卡住）。命令行打印的就是这份测量，`wipe` 删的也
  是它——看到的和删掉的是同一份。删不掉的按路径报告，不四舍五入成"成功"；扫描之后消失的
  路径不算失败。
- **程序那半的名单**：`std::env::current_exe`（从 `$PATH` 之外启动也能找到正在运行的
  自己）、`$PATH` 每个目录下的 `abylab`、`~/.local/bin/abylab`、`$ABYLAB_BIN_DIR/abylab`。
  候选路径必须还叫 `abylab`（改过名的不动）；符号链接连它指向的文件一起进名单，
  `link_target` 有 20 跳上限，成环不会挂。另一个包管理器拥有的路径（`/opt/homebrew`、
  `/homebrew`、任何 `/Cellar/`、`/nix/store`、`/.nix-profile/`）只列 `keep`。
  `$CARGO_HOME/bin`（默认 `~/.cargo/bin`）里的副本标记为 cargo：整批交给
  `cargo uninstall abylab-tui`，让 `~/.cargo/.crates.toml` 的登记一起走；cargo 不在或
  执行失败就退回直接 unlink，报告里明说 cargo 的名单可能还留着这个名字。
- **两半，两个问题**：计划把数据行和程序行列在同一张单子上（`remove` / `keep`），确认却分
  两次：先问数据、再问程序。这样"保留数据、只删程序"是明确答出来的一个组合，而不是让用户
  先清数据再自己删二进制。`--keep-data` 把数据问题固定成"不删"，`--yes` 把两个问题都固定成
  "删"；命令行在 `/dev/tty` 上问 `[y/N]`（从不读 stdin：管道里可能是别的东西），没有终端
  可问就报错退出，绝不默认成"是"。两个问题都答 n 则原样退出。
- **不动 shell 启动文件**：`install.sh` 追加的那行 PATH 留在原处，删二进制不会顺带编辑 rc
  文件——那是用户的文件，命令只把二进制删掉就结束。
- **还在跑的另一个 abylab**：计划里会多一行提示先退出它——它会在下一次偏好变更时把
  `settings.json` 写回来，半清的 home 会自己长回去。
- **删的是正在运行的自己**：Unix 上 unlink 一个正在执行的映像没有问题，进程把报告写完才
  退出；发行目标（Linux musl、macOS）都在这个前提下。测试里扫的目录、`current_exe` 全部
  由调用方传入（`ScanInput`），所以测试不可能碰到真实安装。

## 一次问答，没有界面（`abylab ask`）

`abylab ask "<问题>"` 是 TUI 之外的第二条前端路径（`crates/abylab-tui/src/ask.rs`），
和界面共用同一个 driver：`main.rs` 解析出问题后直接走 `ask::run`，driver 配置来自
`controller::driver_config` —— 同一个工作区、会话库、模型、权限预设、回合预算和压缩策略，
差别只在谁读事件。

- **一轮，然后退出**：只发一条 `Cmd::PromptForSession`，等到 `TurnEnd` 就收工——不排队、不
  插话、没有 `/` 命令，也不带图片。`ask` 是唯一的子命令，只能出现在选项之间（TUI 不接受
  任何位置参数，所以这个词不会有第二种含义）；没加引号的词按空格拼成问题，`--` 之后的
  一律当问题（问题本身以 `-` 开头时用得上）。
- **stdout 只有答案**：答案取"最后一条 assistant 消息"——每次 `StreamEvent::Finished` 落在
  上一条消息的结束处，之后第一个 delta 就是新消息，会清掉上一条（工具调用前那句"我先看看"
  让位给真正的回答，纯工具的一步不写文字、也不会把上一条冲掉）。思考
  （`ReasoningDelta`）、工具卡片、用量、计划都不进 stdout，只有正文进去。
- **三种收尾**：`completed` 打印答案、退出码 0；`incomplete`（被 `max_tokens` 截断）照样
  打印、退出码 1；`interrupted` / `failed` / `error` 一个字都不打印，原因写 stderr、退出码
  1。失败的那一行来自 `report_turn_err`，它在 `TurnEnd` 之后才发，所以结束时还会再读最多
  200ms 把原因捞进来当退出信息。
- **没有键盘可问的两个问题在这里落地**：权限询问（`Event::PermissionAsk`）按会话权限预设
  放行——选 `allow_once` 那个选项，选项里没有"同意"就回 `Cancelled`（工具于是被拒绝），
  工具本身仍受该预设自己的沙箱约束；模型反问（`Event::UserQuestion`）回 `None`，工具把
  "用户取消了这个问题"交给模型，由它自己定夺，而不是替用户编一个答案。`CtlEvent::Error`
  直接结束这一轮（原因照抄、退出码 1），`CtlEvent::Warning` 只写一行 stderr 继续跑——
  启动期的告警（工作区指令、技能发现）走后者正是为了这件事。
- **没有 key 先拒绝**：`--api-key` 或 `/login` 存下的 key 都没有时，在开会话之前就报错退出，
  一个请求都不发。
- **会话照常落盘**：和 TUI 共用 `$ABYLAB_HOME/sessions`，`--session-id <id>` 有快照就恢复
  （恢复出来的历史只用来接着问，不会打印），没有就当新会话来开，所以
  `abylab ask --session-id work "…"` 连问几次就是同一段对话。`--theme` 这类只对屏幕有意义的
  开关在这里不起作用。
- **测试**：`ask.rs` 内部测状态机（答案取哪条消息、三种收尾、两个询问怎么回），
  `crates/abylab-tui/tests/ask_cli.rs` 起一个脚本化的 provider、跑真的二进制，断言 stdout
  只有答案、退出码和 `--session-id` 的接续。

## 终端程序状态协议（OSC 7501）

`abylab`（TUI 与 `abylab ask`）支持 Rex 提出的 Program Status Protocol（OSC 7501 rev 0.4），
无需探测终端能力即可盲发结构化状态（`app=abylab`），由支持该协议的终端自行呈现标签页徽标、
进度条、阻塞提示或事件回调：

- **TUI**：实时上报 `idle`、`working`（含当前工具 / 计划任务与 `todo_write` 百分比 `progress`）、
  `blocked`（未 `/login` 时报 `kind=auth`，工具审批报 `kind=permission`，模型反问报 `kind=question`）、
  `done`、`error`；用户中断（`Esc`）上报 `idle`；切回终端焦点或按键后 `done`/`error` 回落为 `idle`；
  退出或 panic 时通过 `state=clear` 清理全部记录。
- **子代理层级记录**：每个子代理按层级路径 `id`（`parent/child`，自动压缩超长段至规范 32 字节上限内）
  独立上报 `working` / `blocked` / `done` / `error`，子代理触发的权限审批和反问精确归属到对应子代理记录，
  父回合结算或会话切换时清理已结束的子记录。
- **`abylab ask`**：仅在 `stderr` 为 TTY 时写入 `stderr`（永不污染 `stdout` 管道输出），
  退出前上报 `done` / `error` 且不清屏记录，便于终端在命令结束后保留提醒。
- **兼容性与开关**：非 TTY 与 `TERM=dumb` 自动关闭；在 `tmux` 内自动使用 DCS passthrough 封装；
  设置 `ABY_PROGRAM_STATUS=0` 可显式关闭。

## 构建与发布

Linux 只发一种包：musl 静态链接的单一二进制（`x86_64`、`aarch64` 各一个），
不依赖宿主的 libc —— 同一个文件在 glibc 2.x 的老发行版和 Alpine 上都能跑，
所以没有 glibc 下限要长期维护。二进制在 Alpine 容器里用 musl gcc 按架构原生
构建（见 `.github/workflows/release.yml`），`scripts/check-glibc-floor.sh
--static` 断言产物没有动态段、没有 `PT_INTERP`、也没有 `GLIBC_` 符号。

静态不等于自包含：运行时仍然读宿主的两样东西，精简镜像要注意。

- TLS 信任库由 `rustls-platform-verifier` 按发行版探测：
  `/etc/ssl/certs/ca-certificates.crt`（Debian/Ubuntu）、
  `/etc/pki/tls/certs/ca-bundle.crt`（RHEL 系）、`/etc/ssl/cert.pem`（Alpine）
  等路径，`SSL_CERT_FILE`／`SSL_CERT_DIR` 可以覆盖。distroless、scratch 这类
  没有 CA bundle 的镜像会 TLS 握手失败。
- DNS 解析用宿主的配置（`/etc/hosts`、`/etc/resolv.conf`）：静态链接的是我们
  自己带的 libc，解析器还是走宿主那一套。
