# Memo - Windows 会议纪要应用

[中文](./README.md) | [English](./README.en.md)

捕获系统音频和麦克风输入，实时转写，AI 生成结构化会议纪要。后端使用 **Rust** 实现（v2 起替代原 Python 后端，功能与接口保持不变）。

## 功能

- **双通道音频捕获**：同时录制系统播放音（WASAPI loopback）和麦克风输入，自动混合；单路设备打不开时自动回退到其他可用设备
- **多策略音频分段**：VAD（语音活动检测）/ Hybrid（VAD + 最大时长）/ Fixed（固定时长）三种分段策略，录制前可配置；VAD 不可用时自动降级为 Fixed；保留段内停顿，不足 3 秒的段等待 2 秒停顿再切，短碎片合并到下一段而不丢弃
- **会后自动精转**：录音结束后自动对完整录音离线重新转写，结果作为默认版本并据此生成纪要（实时转写保留为 v1，精转失败时回退）
- **纪要详细程度可配置**：简洁 / 标准 / 详细三档（默认详细），详细档增加分议题详细记录、决策事项、关键数据与数字、待确认问题；重新生成纪要时可临时选择档位；长会议全文分段覆盖，不再截断尾部
- **任务状态可恢复**：重新转写、会后精转、重新生成纪要的进度由后端保存，离开详情页再回来仍能看到阶段和真实耗时；会议列表在有进行中会议时自动刷新状态
- **实时语音转写**：通过 OpenAI 兼容 STT API 云端转写，支持中文/英文/自动检测；上一段文字作为 prompt 提供上下文
- **三层 ASR 输出校验**：过滤纯标点、乱码（有效字符占比 < 30%）、幻觉输出（超 35 字/秒）
- **声纹说话人识别**：GE2E d-vector 声纹嵌入 + 在线增量聚类（双门限），录音结束后全局层次聚类（AHC）重新校正标签
- **AI 会议纪要**：调用 OpenAI 兼容 LLM API 生成结构化纪要（摘要 / 关键讨论点 / 行动项 / 下一步，详细档另含分议题记录 / 决策 / 关键数据 / 待确认问题），自动生成会议标题
- **长文本分段处理**：超长转写全文分段摘要后汇总；推理型模型预算不足时加预算重试，连续失败时降级为截断单次生成
- **截断 JSON 抢救**：LLM 输出被截断时尽力修复 JSON，无法解析时明确报错（不伪造纪要）
- **音频导入**：导入 WAV 文件（16 kHz 单声道 16-bit 最佳）生成纪要
- **重转写版本管理**：对完整录音重新转写（短音频整段 + 按句拆分，长音频滑动窗口），结果存入新版本，不覆盖原转写
- **设备信号扫描**：录制前扫描所有音频设备信号强度，录制中支持手动切换设备
- **内置 VAD / 声纹模型**：Silero VAD 与声纹编码器以 ONNX 模型随安装包分发，开箱即用，无需安装 Python / PyTorch；模型加载失败时自动降级（能量 VAD / 顺序标签）
- **任务失败反馈**：重新生成 / 重新转写失败时展示具体原因；应用重启后自动重置遗留的处理中任务
- **多语言支持**：界面中英文切换，纪要输出语言可配置（中文/英文）
- **导出功能**：会议纪要支持导出 Markdown / TXT
- **系统托盘**：最小化到托盘，托盘菜单快捷开始录制

## 技术栈

| 层 | 技术 |
|---|------|
| 前端 | Electron 31 + React 18 + TypeScript + Vite + TailwindCSS |
| 状态管理 | Zustand |
| 路由 | React Router (HashRouter) |
| 国际化 | i18next + react-i18next |
| 波形可视化 | wavesurfer.js |
| 后端 | Rust：axum (HTTP + WebSocket) + tokio |
| 音频 | WASAPI（`wasapi` crate，loopback + 采集端点） |
| VAD / 声纹 | ONNX Runtime（`ort` crate）：Silero VAD + Resemblyzer GE2E 声纹编码器 |
| STT | OpenAI 兼容 API（whisper-1 / SenseVoiceSmall 等） |
| LLM | OpenAI 兼容 API（gpt-4o-mini / deepseek-chat / qwen-plus 等） |
| 数据库 | SQLite（rusqlite，bundled，WAL 模式） |
| 打包 | electron-builder (NSIS) + cargo（单个 `backend.exe` + ONNX 模型） |

## 架构

```
┌──────────────────────────────────────────────────────┐
│ Electron 主进程 (electron/main.ts)                    │
│  窗口管理 · 系统托盘 · IPC 桥接 · 后端进程生命周期       │
└──────────┬──────────────────────────────┬─────────────┘
           │ preload (contextIsolation)    │ spawn (backend-bridge.ts)
           ▼                              ▼
┌─────────────────────┐         ┌──────────────────────────┐
│ React 渲染进程       │  HTTP   │ Rust 后端 (backend/)      │
│ (src/App.tsx)       │  REST   │  axum + tokio             │
│  Dashboard          │ ◄─────► │  127.0.0.1:8765（动态端口）│
│  Recording          │         │                           │
│  MeetingDetail      │  WS     │  WASAPI 采集 → Silero VAD │
│  Settings           │ ◄─────► │  → STT → 声纹说话人识别 → │
└─────────────────────┘         │  LLM 纪要生成              │
                                └──────────────────────────┘
```

- **前端**通过 `window.electronAPI` 获取后端 URL，不硬编码地址
- **后端**为独立 Rust 进程（`backend.exe`），通过本地 HTTP + WebSocket 通信
- **双 WebSocket**：`/ws/transcript/{id}` 实时转写及事件推送，`/ws/minutes/{id}` 纪要连接保活

后端模块与设计细节见 [docs/rust-backend.md](./docs/rust-backend.md)。

## 快速开始

### 环境要求

- Windows 10/11
- Node.js 20+
- Rust stable（≥ 1.88，MSVC 工具链，通过 [rustup](https://rustup.rs) 安装）
- 无需 Python / PyTorch（旧 Python 后端保留在 `legacy/backend-python/` 仅供参考）

### 开发

```powershell
# 1. 克隆仓库
git clone https://github.com/alickjoe/memo-app.git
cd memo-app

# 2. 安装前端依赖
npm install

# 3. 一键启动（cargo 编译后端 → 启动后端 → 启动 Electron）
.\dev.ps1

# 可选参数
.\dev.ps1 -BackendOnly                   # 仅后端
.\dev.ps1 -FrontendOnly                  # 仅前端（假设后端已运行）
.\dev.ps1 -Release                       # 以 release 配置编译后端

# 或分别启动
cargo run --manifest-path backend/Cargo.toml   # 启动后端（默认端口 8765）
npm run dev                                    # 启动前端 + Electron（新终端）
```

`npm run dev` 时若 8765 端口已有后端则直接复用；否则 Electron 会自动启动 `backend/target/{release,debug}/backend.exe`，都不存在时执行 `cargo run --release`。

### 配置 API Key

在应用内 **设置** 页面配置（推荐），或通过环境变量：

| 配置项 | 环境变量 | 说明 |
|--------|---------|------|
| STT API Key | `MEMO_API_KEY` | 语音转写 API 密钥 |
| STT Base URL | `MEMO_STT_API_BASE_URL` | 默认 `https://api.openai.com/v1` |
| LLM API Key | `MEMO_API_KEY` | 纪要生成 API 密钥（可独立配置） |
| LLM Base URL | `MEMO_API_BASE_URL` | 默认 `https://api.openai.com/v1` |

STT 和 LLM 支持独立的 API Key / Base URL / Model 配置，兼容任意 OpenAI 接口服务（OpenRouter、DeepSeek、Qwen 等）。

其他后端环境变量：`BACKEND_PORT`（监听端口，默认 8765）、`DATA_DIR`（数据目录，默认 `~/.memo`）、`MEMO_MODELS_DIR`（ONNX 模型目录）、`RUST_LOG`（日志级别，默认 `info`）。

### 打包

```powershell
# 完整构建（Rust 后端 + 前端 + Electron 安装包）
.\build\build-electron.ps1

# 仅构建 Rust 后端（输出 backend-dist\backend.exe + backend-dist\models\*.onnx）
.\build\build-backend.ps1

# 或使用 npm 脚本（需先执行 build-backend.ps1）
npm run electron:build    # tsc + vite build + electron-builder
```

安装包输出在 `release/` 目录。安装时无需下载任何依赖（不再有 PyTorch 安装步骤）。

### 发布

推送语义化版本 tag 即可触发 GitHub Actions 自动构建并发布 Release：

```bash
git tag v2.0.0
git push origin main --tags
```

## 项目结构

```
memo-app/
├── electron/                   # Electron 主进程
│   ├── main.ts                 # 应用入口、窗口管理、IPC 注册
│   ├── preload.ts              # 预加载脚本（contextIsolation 安全边界）
│   ├── tray.ts                 # 系统托盘（菜单 + 录制状态图标）
│   ├── ipc-handlers.ts         # IPC 消息处理
│   └── backend-bridge.ts       # Rust 后端进程生命周期（端口分配、健康检查、优雅关闭）
├── src/                        # React 前端
│   ├── App.tsx                 # 路由配置（HashRouter 四页面）
│   ├── pages/                  # Dashboard / Recording / MeetingDetail / Settings
│   ├── components/             # UI 组件
│   ├── stores/                 # Zustand 状态管理
│   ├── services/               # api.ts (REST) / websocket.ts (WS)
│   ├── i18n/config.ts          # 中英文翻译资源
│   └── types/electron.d.ts     # Electron API 类型声明
├── backend/                    # Rust 后端（Cargo crate: memo-backend，二进制 backend）
│   ├── Cargo.toml / Cargo.lock
│   ├── src/
│   │   ├── main.rs             # 入口：日志、模型加载、HTTP 服务
│   │   ├── routes.rs           # 全部 REST + WebSocket 路由
│   │   ├── pipeline.rs         # 实时分段流水线、重转写、导入、纪要生成
│   │   ├── state.rs / config.rs / ws.rs / db.rs / wav.rs / onnx.rs
│   │   ├── audio/              # capture.rs（双通道采集）、device.rs、wasapi_backend.rs、vad.rs
│   │   ├── stt.rs              # 云端 STT + 输出校验 + 文件级转写
│   │   ├── llm/                # summarizer.rs（纪要/分段/抢救解析/标题）、prompts.rs
│   │   └── diarization/        # embedding.rs（mel + ONNX）、speaker.rs（在线聚类）、recluster.rs（AHC）
│   ├── models/                 # silero_vad.onnx、voice_encoder.onnx（随安装包分发）
│   ├── scripts/export_models.py# 模型导出 / 对齐基准生成脚本（来源可追溯）
│   └── tests/                  # api.rs 集成测试 + fixtures（Python 声纹对齐基准）
├── legacy/backend-python/      # 旧 Python 后端（仅参考，不参与构建）
├── build/                      # build-electron.ps1、build-backend.ps1、generate-icons.py
├── assets/                     # 应用图标、托盘图标、NSIS 脚本
├── docs/                       # 设计文档（中英双语）
├── .github/workflows/          # lint.yml、build.yml
├── dev.ps1                     # 一键开发启动脚本
├── electron-builder.yml        # electron-builder 打包配置
└── package.json
```

## 数据存储

| 类型 | 路径 | 说明 |
|------|------|------|
| 数据库 | `~/.memo/memo.db` | SQLite，WAL 模式（与 Python 版本格式兼容，升级无需迁移） |
| 录音文件 | `~/.memo/recordings/{meeting_id}.wav` | 16kHz mono 16-bit |
| 后端日志 | `~/.memo/logs/backend.log` | 每次启动覆盖 |
| 前端日志 | `~/.memo/logs/frontend.log` | 每次启动覆盖 |

可通过 `DATA_DIR` 环境变量自定义数据目录（日志目录固定在 `~/.memo/logs`）。

## CI/CD

| Workflow | 触发条件 | 内容 |
|----------|---------|------|
| **Lint** | push/PR to main | `frontend-lint`：ESLint + tsc + Vitest；`backend-lint`：cargo fmt + clippy + cargo test（Linux） |
| **Build & Release** | push to main / tag `v*.*.*` / PR to main | `build`：Windows 上 clippy + cargo test（含 WASAPI 与 ONNX）→ cargo release 构建 → Vite 前端 → electron-builder NSIS 安装包 → tag 时发布 GitHub Release |

CI 检查与本地等价命令：

| CI 检查 | 本地等价命令 |
|---------|-------------|
| `frontend-lint` | `npm run lint && npm run typecheck && npm run test` |
| `backend-lint` | `cd backend; cargo fmt --check; cargo clippy --all-targets -- -D warnings; cargo test` |
| `build` | `.\build\build-backend.ps1; npm run build; npx electron-builder` |

## 开发命令

```powershell
# 开发
.\dev.ps1                       # 一键启动 后端 + Electron（推荐）
npm run dev                     # 仅前端 + Electron（假设后端已运行）

# 前端 Lint / 类型检查（代码变更后必须执行）
npm run precommit               # eslint + tsc --noEmit
npm run test                    # Vitest 前端测试

# Rust 后端
cd backend
cargo fmt                       # 格式化
cargo clippy --all-targets -- -D warnings
cargo test                      # 单元测试 + API/流水线集成测试

# 构建
npm run build                   # tsc + vite build
npm run electron:build          # 构建 + electron-builder 打包
```

## 第三方模型

| 模型 | 来源 | 许可证 |
|------|------|--------|
| `backend/models/silero_vad.onnx` | [snakers4/silero-vad](https://github.com/snakers4/silero-vad) | MIT |
| `backend/models/voice_encoder.onnx` | [resemble-ai/Resemblyzer](https://github.com/resemble-ai/Resemblyzer) 预训练 GE2E 编码器导出 | Apache-2.0 |

## 许可证

MIT
