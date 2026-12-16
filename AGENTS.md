# AGENTS.md — Memo App

## 三运行时边界

| 运行时 | 入口文件 | 职责 |
|--------|----------|------|
| **Electron 主进程** | `electron/main.ts` | 窗口/Tray/IPC 管理，通过 `electron/backend-bridge.ts` 启动/停止 Rust 后端 |
| **React 渲染进程** | `src/main.tsx` → `src/App.tsx` | HashRouter 四页面 (Dashboard/Recording/MeetingDetail/Settings)，通过 `src/services/api.ts` 调后端 REST，`src/services/websocket.ts` 接收推送 |
| **Rust 后端** | `backend/src/main.rs` | axum + tokio (127.0.0.1:8765)，音频采集→VAD→STT→声纹→LLM 流水线，`/ws/transcript/{id}` 和 `/ws/minutes/{id}` 双 WebSocket |

IPC 桥接：`electron/preload.ts` → `src/types/electron.d.ts` (类型声明) → 渲染进程 `window.electronAPI`

旧 Python 后端位于 `legacy/backend-python/`，仅供对照，不参与构建与 CI，不要修改。后端设计与模块对照见 `docs/rust-backend.md`。

## 模块联动检查清单

修改以下模块时，需同步检查关联文件：

| 修改模块 | 需检查的关联文件 |
|----------|------------------|
| `backend/src/stt.rs` | `backend/src/pipeline.rs` `transcribe_segment()` WebSocket 推送、`src/components/TranscriptStream.tsx` 展示格式、`src/services/websocket.ts` 连接逻辑 |
| `backend/src/audio/capture.rs` / `wasapi_backend.rs` | `backend/src/pipeline.rs` `process_audio_pipeline()`、`backend/src/routes.rs` 设备接口、`src/components/AudioSourcePanel.tsx` 设备列表 |
| `backend/src/audio/vad.rs` | `backend/src/pipeline.rs` 策略自动降级 (VAD degraded→fixed)、`/api/system/engine-status`、`src/pages/Settings.tsx` 录音参数与引擎状态 |
| `backend/src/llm/summarizer.rs` | `backend/src/pipeline.rs` `generate_minutes()`、`src/components/MinutesPanel.tsx` 展示 |
| `backend/src/diarization/*` | `backend/scripts/export_models.py` + `backend/tests/fixtures/`（声纹对齐基准）、`backend/src/pipeline.rs` 说话人标签 |
| `backend/src/routes.rs`（接口 JSON） | `src/services/api.ts`、`src/types/`、`backend/tests/api.rs` |
| `electron/preload.ts` | `electron/ipc-handlers.ts`、`src/types/electron.d.ts`、`src/tests/setup.ts` |
| `src/stores/*.ts` (Zustand) | `src/pages/*.tsx` 消费该 store 的页面、`src/services/api.ts` 调用链 |

## 常用命令

```bash
# 开发启动
.\dev.ps1                       # 一键 cargo build 后端 + 启动后端 + Electron (推荐)
npm run dev                     # 仅前端 + Electron (复用已运行后端，或自动启动 backend.exe)

# 构建
npm run build                   # tsc + vite build
.\build\build-backend.ps1       # cargo build --release → backend-dist/ (exe + ONNX 模型)
npm run electron:build          # 构建 + electron-builder 打包

# Lint / 类型检查
npm run lint                    # eslint src/ electron/ --ext .ts,.tsx
npm run typecheck               # tsc --noEmit
npm run precommit               # lint + typecheck (每次代码变更后必须执行)

# Rust 后端
cd backend; cargo fmt --all -- --check
cd backend; cargo clippy --all-targets -- -D warnings
cd backend; cargo test          # 单元测试 + tests/api.rs 集成测试
```

## 高风险区域

- **`backend/src/pipeline.rs`** — 实时流水线 `process_audio_pipeline()`（VAD 多策略切换/滞回状态机、尾段处理）、重转写串行锁、纪要状态流转（标题写入后才置 done）
- **`backend/src/audio/capture.rs` + `wasapi_backend.rs`** — 采集线程 + loopback 读取线程、设备回退与手动切换重建、WAV 落盘在 `stop()` 中同步 finalize（会后重聚类依赖完整文件）；WASAPI 代码仅在 Windows CI 编译
- **`backend/src/stt.rs` / `llm/summarizer.rs`** — `danger_accept_invalid_certs(true)` 全局禁用证书验证 (企业网络兼容)、API key 明文从 settings 表读取；所有长度判断按字符数（非字节）
- **`backend/src/diarization/embedding.rs`** — mel/分片逻辑须与 Python 基准一致（`embedding_matches_python_reference` 测试守护）
- **`electron/backend-bridge.ts`** — 后端进程生命周期（`/api/shutdown` 优雅退出 → 3 秒后强制结束）、端口动态分配、开发模式 exe/cargo run 回退
- **`electron/main.ts`** — `before-quit` 清理链 (Tray→后端→窗口)、`contextIsolation: true` 安全边界、窗口关闭最小化到托盘逻辑

## 预提交验证流程（强制）

任何代码变更（`src/`、`electron/`、`backend/` 或配置文件）后，任务收尾前必须执行：

1. 运行 `npm run precommit`（等价于 `npm run lint` + `npm run typecheck`）
2. 涉及 `backend/` 时追加 `cd backend; cargo fmt --all -- --check; cargo clippy --all-targets -- -D warnings; cargo test`
3. 检查输出：全部无 error 才算通过；若有 error，修复后必须重新运行直到全部通过
4. 验证通过前不得结束任务、不得请求提交代码；会话日志中须保留 `npm run precommit` 的实际输出作为验证证据

## CI 交付验收（强制）

交付完成以 **本地验证 + CI 通过** 双轨为准，提交、PR 或合并操作前必须同时满足：

1. **本地验证** — `npm run precommit` 通过；涉及 Rust 后端时追加 `cargo fmt --check` + `cargo clippy -D warnings` + `cargo test`
2. **CI 通过** — GitHub Actions 的 `Lint` 与 `Build & Release` 两个 workflow 的最新执行均为 `success`（状态查 https://github.com/alickjoe/memo-app/actions ）
3. **CI 触发条件** — 两个 workflow 均已配置 `push`（main/标签）与 `pull_request`（目标 main）双触发；推送后须等待 CI 完成，CI 未通过前不得标记任务完成、不得请求合并
4. **分支保护** — main 分支的 required status checks 为 `frontend-lint`、`backend-lint`、`build`；PR 显示 "Some checks haven't completed yet" 时须等待全部通过后再合并

CI 检查与本地等价命令的对应关系：

| CI 检查 | 本地等价命令 | 覆盖范围 |
|---------|--------------|----------|
| `frontend-lint` (Lint workflow) | `npm run lint` + `npm run typecheck` + `npm run test` | 前端 ESLint / TS / Vitest |
| `backend-lint` (Lint workflow) | `cd backend; cargo fmt --all -- --check; cargo clippy --all-targets -- -D warnings; cargo test` | Rust 格式 / 静态检查 / 测试（Linux） |
| `build` (Build & Release workflow) | `cargo clippy` + `cargo test --release`（Windows）+ `.\build\build-backend.ps1` + `npm run build` + `npx electron-builder` | Windows 专属代码检查 / 后端构建 / 前端构建 / 安装包 |

## 关键约定

- **Rust 后端是独立进程** — 修改后端代码后必须重新编译并重启（`.\dev.ps1` 自动 `cargo build`），前端热更新不会重载后端
- **前端通过 `window.electronAPI` 获取后端 URL** — 不要硬编码 `localhost:8765`；非 Electron 环境此 API 不存在
- **接口兼容** — 路由、JSON 字段、WebSocket 事件、settings 键名与 SQLite 表结构需与前端/旧数据保持兼容；变更接口时同步 `backend/tests/api.rs`
- **ONNX 模型** — `backend/models/*.onnx` 为二进制资产（`.gitattributes` 标记 binary），由 `backend/scripts/export_models.py` 生成，不要手动编辑；行尾转换工具不得作用于 `models/` 与 `tests/fixtures/`
- **每次代码变更后必须运行 `npm run precommit`（强制）** — 即 `npm run lint && npm run typecheck`；lint/typecheck 全部通过前，任何任务不得视为完成。此约束对 `src/`、`electron/`、`backend/` 的代码修改会话均生效
- **日志位置** — 后端 `~/.memo/logs/backend.log`，前端 `~/.memo/logs/frontend.log`
- **数据库** — `~/.memo/memo.db`（可用 `DATA_DIR` 覆盖），SQLite via `rusqlite`，由 `backend/src/db.rs` 管理 schema 与幂等迁移
- **文档双语** — `README.md`（中文）/ `README.en.md`（英文）、`docs/*.md` / `docs/*.en.md` 需同步更新
