# Spec：任务状态持久可见、会议列表实时刷新、纪要详细程度可配置

[中文](./spec-task-status-and-minutes-detail.md) | [English](./spec-task-status-and-minutes-detail.en.md)

状态：**已实施**（2026-12-16 确认并实施；已确认：纪要做「简洁 / 标准 / 详细」三档预设，默认「详细」；详细档新增四个板块；全局设置 + 重新生成时可临时选档；会议列表只需状态徽章实时更新。实施中实测后追加的调整见第 8 节）

目标版本：v2.2.0

---

## 1. 问题与根因

### 1.1 离开详情页再回来，看不到重转写 / 精转进度

| 现象 | 根因 |
|------|------|
| 手动「重新转写」后回到列表再进来，蓝色进行中横幅消失，只剩纪要页的转圈 | `isRetranscribing`、`pendingRetranscribeVersion`、`retranscribeStage` 都是 `MeetingDetail` 组件的本地 state，组件卸载即丢失 |
| v2.1 录音结束后的自动精转，回来后看不到阶段 | 阶段只通过 WS `retranscribe_stage` 事件推送，后端不保存；重新进入页面时 WS 重连，但已经错过了之前的阶段事件，要等下一个阶段事件才会显示 |
| 「重新生成纪要」同样丢失 | `isRegenerating` 也是本地 state |
| 横幅计时从 0 开始 | `TaskStatusBar` 用组件挂载时刻计时，不是任务真实的开始时间 |

后端唯一持久化的信息是 `meetings.status = 'processing'`，从中无法区分是哪种任务、进行到哪个阶段。

### 1.2 会议列表状态不实时

[Dashboard.tsx](../src/pages/Dashboard.tsx) 只在挂载时调用一次 `fetchMeetings()`，之后既不轮询也不订阅推送。点进详情页再返回会让 Dashboard 重新挂载，所以「点进去再出来才刷新」。

### 1.3 纪要内容偏少

`backend/src/llm/prompts.rs` 写死了篇幅上限：摘要「2-3 句」、关键讨论点「3-5 个，每个 1-2 句」；长文本（> 8000 字）分段时每段也只要求「2-3 句」，再汇总一次，信息损失更大。

本机实测：一场 40 分钟的会议，转写 10,072 字，纪要合计约 950 字（摘要 156 字、5 个讨论点、5 个行动项）。具体数字、结论和未决问题大多没有保留下来。

---

## 2. 方案 A：任务状态由后端保存，详情页可恢复

### 2.1 后端任务登记表（内存）

在 `AppState` 中增加 `tasks: Mutex<HashMap<String, TaskInfo>>`（`backend/src/state.rs`）：

```rust
pub struct TaskInfo {
    pub kind: &'static str,      // "live_refine" | "retranscribe" | "regenerate" | "import" | "minutes"
    pub stage: Option<String>,   // "transcribing" | "reclustering" | "minutes"
    pub version: Option<i64>,    // 重转写 / 精转的目标版本
    pub started_at: String,      // ISO 时间，用于横幅计时
}
```

| 写入点（`backend/src/pipeline.rs` / `routes.rs`） | kind | 说明 |
|---|---|---|
| `finish_live_meeting` 开始精转 | `live_refine` | 录音结束后自动精转 |
| `retranscribe_meeting` 端点受理 | `retranscribe` | 手动重新转写 |
| `regenerate_minutes` 端点受理 | `regenerate` | 重新生成纪要 |
| `process_imported_audio` 开始 | `import` | 导入音频 |
| 精转失败回退、直接生成纪要 | `minutes` | 仅生成纪要阶段 |

- `push_retranscribe_stage()` 推送 WS 事件的同时更新 `stage`，保证"推送的"和"能查到的"一致。
- 任务结束（`done` / `error`，包括 `generate_minutes` 的失败路径和重转写 crash 兜底）时移除该条目。
- 只存内存即可：后端重启后启动看门狗会把遗留的 `processing` 置为 `error`（`INTERRUPTED_BY_RESTART`），不需要跨重启恢复。

### 2.2 接口

`GET /api/meetings/{id}` 响应新增 `task` 字段（没有任务时为 `null`），其他字段保持不变：

```json
{ "meeting": {...}, "task": {"kind": "retranscribe", "stage": "reclustering", "version": 3, "started_at": "2026-12-16T09:01:02Z"}, ... }
```

### 2.3 前端（`src/pages/MeetingDetail.tsx`）

- `loadMeeting()` 读取 `task`，恢复页面状态：
  - `retranscribe`：`isRetranscribing = true`，`pendingRetranscribeVersion = task.version`，`retranscribeStage = task.stage`，并重新启动 2 秒完成检测轮询（与点击按钮后的逻辑相同）
  - `regenerate`：`isRegenerating = true`，并视为已经观察到进行中状态（`regenPendingSeenRef = true`）
  - `live_refine`：直接显示 v2.1 的"正在用完整录音精转"横幅（不再依赖必须先收到一条 WS 阶段事件）
  - `import` / `minutes`：显示"正在生成纪要"横幅
- `TaskStatusBar` 增加可选的 `startedAt` 属性，计时从任务真实开始时间算起，回到页面后不会从 0 秒重新计时。
- 现有的 WS 事件处理与 3 秒兜底轮询保持不变，只是改为由 `task` 驱动初始状态。

---

## 3. 方案 B：会议列表状态实时更新

只要求状态徽章（录制中 / 处理中 / 已完成 / 失败）和标题实时更新，不显示阶段文字。

- **轮询**：`Dashboard` 挂载后，只要列表中存在 `recording` 或 `processing` 的会议，就每 3 秒请求一次 `GET /api/meetings`；所有会议都结束后停止轮询，卸载时清理定时器。
- **窗口聚焦**：窗口重新获得焦点（`visibilitychange` / `focus`）时立即刷新一次，覆盖"从托盘恢复窗口"的场景。
- **刷新时不闪烁**：轮询刷新不触发 `loading` 状态（`fetchMeetings({ silent: true })`），避免列表闪动。
- **为什么不用全局 WebSocket**：后端本机运行、列表接口很轻；轮询无需新增协议，只在有进行中会议时才发请求。如果以后需要秒级刷新，再考虑增加 `/ws/meetings`。

---

## 4. 方案 C：纪要详细程度三档可配置

### 4.1 档位定义

新增设置键 `llm_minutes_detail`，取值 `concise` / `standard` / `detailed`。**不存在或为空时按 `detailed` 处理**，即升级后默认使用"详细"。

| 板块 | 简洁 `concise` | 标准 `standard`（与 v2.1 一致） | 详细 `detailed` |
|------|------|------|------|
| 摘要 `summary` | 1-2 句 | 2-3 句 | 一段 4-6 句：会议目的、主要结论、整体进展 |
| 关键讨论点 `key_points` | ≤3 条，每条 1 句 | 3-5 条，每条 1-2 句 | 5-8 条一句话要点（相当于速览） |
| **分议题详细记录** `topics` | — | — | 每个实质议题一条：`{title, background, discussion, conclusion}`；覆盖会上所有实质议题，不设数量上限 |
| **决策事项** `decisions` | — | — | 会上明确做出的决定 |
| **关键数据与数字** `key_figures` | — | — | 金额、比例、日期、版本号、指标等，标明含义与出处（例如"泰国实施推迟至第 15 周"） |
| 行动项 `action_items` | 明确的待办事项 | 同左，附负责人 / 截止时间（如提及） | 同左；负责人或时间未提及时注明"未明确" |
| **待确认 / 开放问题** `open_questions` | — | — | 未达成结论、需会后确认的问题 |
| 下一步 `next_steps` | 1 句 | 简要说明 | 一段说明 |

通用要求（三档都加）：只依据转写内容，不编造；转写不清的地方注明"转写不清"，不猜测人名和数字。

### 4.2 Prompt 与生成（`backend/src/llm/prompts.rs`、`summarizer.rs`）

- `DEFAULT_SYSTEM_PROMPT` / `EN_SYSTEM_PROMPT` 改为函数 `system_prompt(level, english)`，按档位生成要求和 JSON 格式说明；"详细"档的 JSON 包含四个新字段。
- 输出 token 预算按档位设置：`concise` / `standard` 沿用 4000；`detailed` 调整为 8000（兼顾推理型模型；实施时根据实测改为 32000 + 64000 重试，见第 8 节）。现有的截断 JSON 抢救逻辑继续生效。
- **长文本分段**（> 8000 字）：
  - "详细"档的分段 prompt 改为要求输出本段的议题、关键数字、决定和未决问题（约 300-500 字），不再是"2-3 句"
  - 分段预算 `CHUNK_SUMMARY_MAX_TOKENS` 从 2000 改为 3000，重试预算从 4000 改为 6000
  - 汇总 prompt 带上档位要求，并明确"合并重复议题、保留所有数字和结论"
  - "简洁" / "标准"档保持现有的分段 prompt
- 标题生成逻辑不变。

### 4.3 存储（`backend/src/db.rs`，幂等迁移）

`minutes` 表新增列：`topics TEXT`、`decisions TEXT`、`key_figures TEXT`、`open_questions TEXT`（均为 JSON 数组）、`detail_level TEXT`。历史纪要这些列为空，读取时按空数组处理。`parse_response` 和截断 JSON 抢救逻辑同步支持新字段：缺失时为空数组；`topics` 中格式不对的条目丢弃，不让整份纪要失败。

### 4.4 接口

- `GET /api/meetings/{id}` 的 `minutes` 新增 `topics`、`decisions`、`key_figures`、`open_questions`（默认 `[]`）和 `detail_level`（历史纪要为 `null`）；原有字段不变。
- `POST /api/meetings/{id}/regenerate` 可选请求体 `{"detail_level": "concise" | "standard" | "detailed"}`，只对本次生成生效，不修改全局设置；不传则使用全局设置；传入非法值返回 400。
- 设置接口无需改动（`llm_minutes_detail` 走通用的 settings 读写）。

### 4.5 前端

- **设置页**（`src/pages/Settings.tsx`）：在 LLM 区域的"纪要输出语言"下方增加"纪要详细程度"下拉框（简洁 / 标准 / 详细），附一行说明：详细档更全面，但生成更慢、消耗更多 token。
- **重新生成纪要**：点击按钮后弹出一个小的选择框（默认选中全局设置的档位），确认后带 `detail_level` 发起请求。现有的确认、进行中和失败反馈流程不变。
- **纪要展示**（`src/components/MinutesPanel.tsx`），顺序为：摘要 → 关键讨论点 → 分议题详细记录 → 决策事项 → 关键数据与数字 → 行动项 → 待确认问题 → 下一步。新板块只在内容非空时显示，所以历史纪要和简洁 / 标准档的显示与现在完全一致。"分议题详细记录"每个议题用小标题加背景 / 讨论 / 结论三行展示。
- **导出**：Markdown / TXT 导出（`handleExport`）按相同顺序包含新板块。
- **i18n**：新增板块标题和设置项的中英文文案；板块标题语言跟随 `minutes.language`（沿用 v1.3.3 的规则）。
- **类型**：同步更新 `src/types/` 中的 `Minutes` 类型。

---

## 5. 测试计划

**后端**（`cargo test`）
- prompts：三档 × 中英文的 system prompt 都包含各自的字段要求，"详细"档包含四个新字段
- `parse_response`：新字段正常解析；缺失时为空数组；`topics` 中格式不对的条目被丢弃；截断 JSON 抢救后能保留已完整输出的议题
- 预算：`detailed` 使用 8000，长文本分段使用 3000 / 6000
- `tests/api.rs`：
  - `GET /api/meetings/{id}` 在精转、重转写、重新生成过程中返回对应的 `task`（kind / stage / version），结束后为 `null`；失败路径同样会清除
  - `regenerate` 带 `detail_level` 时只影响本次生成，不写入设置；非法值返回 400
  - 新字段写入数据库后能通过 GET 读回；历史纪要行返回空数组

**前端**（`npm run test`）
- MeetingDetail：加载到带 `task` 的会议时，显示对应横幅和阶段（覆盖 retranscribe / regenerate / live_refine）
- Dashboard：存在进行中会议时轮询，状态变为 `done` 后徽章更新并停止轮询；没有进行中会议时不轮询
- MinutesPanel：新板块非空时渲染，为空时不渲染
- Settings：详细程度下拉框保存为 `llm_minutes_detail`
- 导出内容包含新板块

**真实验证**：用本机那场 40 分钟会议（转写 10,072 字）分别按三档重新生成，记录纪要字数和耗时，写进 PR 描述。

---

## 6. 影响与风险

- **费用与耗时**：详细档输出约为现在的 3-5 倍，生成时间相应变长；长文本分段的预算也有所增加。设置页的说明文字会提示这一点。
- **兼容性**：只新增字段、列和可选请求体，旧数据和旧接口调用都不受影响；旧版前端会忽略新字段。
- **模型差异**：小模型可能不严格遵守嵌套的 `topics` 结构，由解析容错兜底（丢弃格式不对的条目，其他板块照常显示）。
- **轮询**：只在有进行中会议时每 3 秒请求一次本机接口，开销可以忽略。

## 7. 实施拆分

| # | 内容 | 涉及文件 |
|---|------|----------|
| 1 | 任务登记表 + `task` 字段 + 详情页恢复 + 横幅真实计时 | `state.rs`、`pipeline.rs`、`routes.rs`、`MeetingDetail.tsx`、`TaskStatusBar.tsx` |
| 2 | Dashboard 轮询 + 窗口聚焦刷新 | `Dashboard.tsx`、`stores/meetings.ts` |
| 3 | 三档 prompt、预算、长文本分段 | `prompts.rs`、`summarizer.rs` |
| 4 | minutes 新列、解析、接口、regenerate 选档 | `db.rs`、`summarizer.rs`、`pipeline.rs`、`routes.rs`、`tests/api.rs` |
| 5 | 设置页、重新生成选档、MinutesPanel、导出、i18n、类型 | `Settings.tsx`、`MeetingDetail.tsx`、`MinutesPanel.tsx`、`i18n/config.ts`、`src/types/` |
| 6 | 文档（README 双语、`docs/rust-backend*.md`）、版本号升到 2.2.0、PR、CI、发版 | — |

---

## 8. 实施中的调整（真实会议实测后确认）

用本机一场 40 分钟会议（转写 60,801 字，模型 deepseek-v4.1-flash，推理型）实测后做了以下调整：

| 项目 | 原方案 | 调整后 | 原因 |
|------|--------|--------|------|
| 长文本分段上限 | 最多 8 段（约 48000 字），超出部分丢弃 | **取消上限**，全文分段覆盖（2026-12-16 确认） | 该会议最后 3 段（约 25%）被丢弃，只有一条 warning；约 30 分钟以上的会议都会受影响 |
| 详细档输出预算 | 8000 | 首次 **32000**，没有拿到可用内容时用 **64000** 重试一次（2026-12-16 确认） | 成功时实际消耗 11000-23000 token（正文约 7000-8000，其余是推理），推理有时会超过 32000；24000 和 32000 都是我们自己的配置，模型本身最多可输出约 39 万 token |
| 重试条件 | — | 只有完全没有可用内容（空内容或 JSON 无法抢救）时才重试；截断但能抢救的结果直接采用 | 避免每次都多等一轮 |
| 详细档 JSON 字段顺序 | `topics` 在前 | 短列表（决策、行动项、关键数据、待确认问题、下一步）在前，`topics` 放最后 | 被截断时只丢末尾几个议题；页面显示顺序不变 |
| 议题篇幅 | 不限 | 每个字段 1-3 句，合并相近议题 | 控制输出量 |
| 请求超时 | 120 秒 | 按预算计算：每 100 token 1 秒，最少 120 秒 | 64000 预算的重试需要更长时间 |
| 推理强度 | — | 详细档请求带 `reasoning: {effort: "low"}`；请求被拒时先去掉该参数重试，只有去掉后成功才认定服务商不支持，之后不再发送 | 实测对该模型的效果不明显，保留是为了其他遵守该参数的模型 |
| 服务商输出上限 | — | 请求以 400/422 被拒时依次降到 16384 → 8192 → 4000，并记住能成功的上限；保存设置时清空这些记忆 | 默认模型 gpt-4o-mini 最多 16384、DeepSeek 官方接口最多 8192，直接发 32000 会被拒绝导致纪要失败（代码评审发现） |
| 诊断日志 | — | 每次纪要调用记录 prompt / completion token、正文长度和 `finish_reason` | 便于判断是推理耗尽还是正文截断 |

实测结果（同一场会议）：

| 档位 | 纪要字数 | 耗时 | 说明 |
|------|----------|------|------|
| 简洁 | 约 740-1140 字 | 约 30 秒 | 3 个要点 |
| 标准 | 约 1400-2200 字 | 约 35 秒 | 与 v2.1 相同 |
| 详细 | 约 7800-8800 字 | 1.5-4 分钟 | 12-20 个议题、6-10 项决策、9-11 条关键数据、14-21 个待确认问题、18-28 个行动项；最终调整后连续 3 次全部成功，其中 1 次靠重试完成 |
