# Rust 后端迁移说明

[中文](./rust-backend.md) | [English](./rust-backend.en.md)

v2 起，Memo 后端由 Python（FastAPI + PyTorch）迁移为 Rust（axum + ONNX Runtime）。HTTP / WebSocket 接口、数据库结构、录音文件格式、分段与识别算法均保持不变，前端只需改动设置页的引擎状态展示。旧代码保留在 `legacy/backend-python/` 仅供对照，不参与构建与 CI。

## 1. 目标与原则

- **功能不变**：路由路径、请求/响应 JSON 结构、WebSocket 事件类型与字段、settings 键名、SQLite 表结构全部沿用。
- **开箱即用**：Silero VAD 与声纹编码器以 ONNX 模型随安装包分发，不再需要 Python、PyTorch、Resemblyzer，也不再有 frozen/source 双模式。
- **算法对齐**：mel 频谱、分片、音量归一化、在线聚类、AHC 重聚类等逐行复刻 Python 实现，并用 Python 生成的基准数据做单元测试对齐（声纹嵌入余弦相似度 > 0.9999）。
- **可测试**：采集、VAD、STT、LLM、声纹引擎均通过 trait 注入，测试用假实现替代硬件与网络。

## 2. 模块对照

| Python（legacy） | Rust（backend/src） | 职责 |
|---|---|---|
| `main.py`（路由） | `routes.rs` | 全部 REST + WebSocket 路由 |
| `main.py`（流水线） | `pipeline.rs` | 实时分段、重转写、导入、纪要生成 |
| `main.py`（全局状态 / 配置） | `state.rs`、`config.rs`、`ws.rs` | 共享状态、录音/声纹配置、WS 连接池 |
| `audio/capture.py`、`mixer.py` | `audio/capture.rs` | 双通道采集、回退、混音、WAV 落盘、手动切换 |
| `audio/sc_pcm_patch.py` | `audio/wasapi_backend.rs` | WASAPI 共享模式 + AUTOCONVERTPCM，自建 float32 格式，天然兼容 PCM 混音格式端点 |
| — | `audio/device.rs` | 设备抽象（Windows: WASAPI；其他平台: 空实现） |
| `audio/vad.py` | `audio/vad.rs` | Silero VAD（ONNX）+ 能量回退 + 滞回状态机 |
| `stt/engine.py` | `stt.rs` | 云端 STT、三层校验、整段/滑窗文件转写 |
| `llm/summarizer.py`、`prompts.py` | `llm/summarizer.rs`、`llm/prompts.rs` | 纪要、分段摘要与重试、截断 JSON 抢救、标题 |
| `diarization/embedding.py` | `diarization/embedding.rs` | mel 频谱 + GE2E ONNX 推理 |
| `diarization/speaker.py` | `diarization/speaker.rs` | 在线双门限增量聚类 |
| `diarization/recluster.py` | `diarization/recluster.rs` | 会后 AHC 重聚类与落库 |
| `storage/db.py` | `db.rs` | SQLite（rusqlite bundled）、幂等迁移 |
| — | `onnx.rs`、`wav.rs` | ONNX Runtime 会话、WAV 读写 |
| `tests/*.py`（pytest） | 各模块 `#[cfg(test)]` + `tests/api.rs` | 单元测试 + API/流水线集成测试 |

## 3. 主要依赖

| crate | 用途 |
|---|---|
| `axum` / `tokio` / `tower-http` | HTTP + WebSocket 服务、异步运行时、CORS |
| `rusqlite`（bundled） | SQLite，单连接 + WAL，与旧库文件完全兼容 |
| `reqwest`（rustls） | STT / LLM 调用；与旧版一致，关闭证书校验以兼容企业 TLS 代理 |
| `ort` | ONNX Runtime（构建时自动下载预编译库并静态链接） |
| `realfft` | mel 频谱的 STFT |
| `wasapi`（仅 Windows） | 设备枚举、loopback 与麦克风采集 |
| `tracing` | 日志输出到 stdout 与 `~/.memo/logs/backend.log` |

## 4. 内置模型

| 文件 | 来源 | 输入 / 输出 |
|---|---|---|
| `models/silero_vad.onnx` | snakers4/silero-vad 官方 ONNX（MIT） | `input[1, 64+512]`、`state[2,1,128]`、`sr` → `output`、`stateN`；按官方 `OnnxWrapper` 维护 64 样本上下文与循环状态 |
| `models/voice_encoder.onnx` | Resemblyzer 预训练 GE2E 编码器导出（Apache-2.0） | `mels[batch,160,40]` → `embeds[batch,256]`（已 L2 归一化） |

模型由 `backend/scripts/export_models.py` 生成（导出后与 PyTorch 输出最大误差约 3e-7），该脚本同时生成 `tests/fixtures/voiceprint_reference.*` 作为 Rust 实现的对齐基准。

模型目录查找顺序：`$MEMO_MODELS_DIR` → `<backend.exe 所在目录>/models` → crate 内 `backend/models`（开发模式）。模型缺失或加载失败时：VAD 降级为能量检测（分段策略自动切换为 fixed），声纹降级为顺序标签并推送 `diarization_degraded` 事件。

## 5. 接口

接口与 Python 版一致，仅系统类接口调整：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/health` | `{"status":"ok","version":"<crate 版本>","backend":"rust"}` |
| POST | `/api/shutdown` | 停止采集并**优雅退出进程**（旧版仅停止采集） |
| GET | `/api/audio/devices` · POST `/api/audio/scan-devices` · GET `/api/audio/signal-status` | 设备列表 / 信号扫描 / 实时 RMS |
| POST | `/api/record/start` · `stop` · `pause` · `resume` · `switch-device` | 录制控制 |
| GET/PUT/DELETE | `/api/meetings`、`/api/meetings/{id}` | 会议列表、详情、改标题、删除 |
| POST | `/api/meetings/{id}/regenerate`、`/retranscribe` | 重新生成纪要（可选请求体 `{"detail_level": "concise" \| "standard" \| "detailed"}`，只对本次生效）/ 重新转写 |
| POST | `/api/import/audio` | 导入 WAV |
| GET/PUT | `/api/settings` | 设置读写（值按 Python `str()` 规则存储，如 `True`、`15.0`） |
| GET | `/api/system/engine-status` | **新增**：`vad_engine`（silero/energy）、`vad_error`、`diarization_available`、`diarization_error`、`diarization_enabled` |
| GET | `/api/usage/stats` | 调用次数与估算费用 |
| WS | `/ws/transcript/{id}` | 推送 `transcript`、`device_switched`、`diarization_degraded`、`speakers_updated`、`retranscribe_stage`、`retranscribe_done`、`minutes_ready`、`minutes_error` |
| WS | `/ws/minutes/{id}` | 保持连接（与旧版一致，不推送） |

已移除：`/api/system/torch-status`、`/api/system/install-torch`、`/api/system/install-resemblyzer`、`/api/system/backend-mode`，以及 Electron 侧的 `installTorch`、`restartBackend`、`getPythonInfo`、`uninstallManagedPython`、`getBackendMode` IPC。

## 6. 与 Python 版的细微差异

以下差异均为修正或因架构变化产生，不影响正常使用：

1. **Shutdown**：`/api/shutdown` 会让后端进程优雅退出（数据库正常关闭），Electron 3 秒内未退出才强制结束。
2. **重转写 / 导入的失败状态**：纪要生成失败时会议保持 `error` 状态并保留原因；旧版会在之后被覆盖为 `done`。`retranscribe_done` 仅在成功时推送。
3. **仅 loopback 可用时的节奏**：麦克风全部不可用时，采集按 100 ms 节奏等待 loopback 数据，没有声音时补静音；旧版会无节奏地快速写入静音块。
4. **默认系统音频设备**：首次录制优先使用系统默认播放设备的 loopback；旧版取枚举到的第一个 loopback 设备。
5. **无文本的导入**：导入音频转写不出任何文本时，会议标记为 `done`（无纪要）；旧版因内部异常落为 `error`。

## 7. 测试与质量

```powershell
cd backend
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- 单元测试覆盖：STT 校验与分句、LLM 解析/抢救/分段重试/降级、VAD 滞回、mel 与声纹嵌入对齐 Python 基准、在线聚类、AHC、重聚类落库、WAV 读写、设备回退与切换通知、配置加载。
- `tests/api.rs` 集成测试覆盖：录制 API、设置读写、引擎状态、八种分段场景（含短段合并与最短段长）、WebSocket 消息格式、任务失败反馈、启动看门狗、重转写版本与阶段事件、录音结束自动精转与失败回退、后台任务状态（`task` 字段）、纪要档位与新板块、会议增删改。
- Windows 专属的 WASAPI 代码由 Build & Release workflow 在 `windows-latest` 上执行 clippy 与 `cargo test`。

## 8. 开发提示

- 修改后端后需重新编译并重启（`.\dev.ps1` 会自动 `cargo build`）；前端热更新不会重载后端。
- 首次编译会下载 ONNX Runtime 预编译库（约数十 MB），之后走 cargo 缓存。
- 如需重新生成模型或对齐基准，按 `backend/scripts/export_models.py` 顶部说明创建临时 Python 环境运行即可（运行时不需要 Python）。

## 9. 实时分段与会后精转（v2.1）

v2.0 的实时 VAD 分段在停顿阈值较短时（如 `silence_frames=3`、`hangover_frames=1`，约 0.4 秒）会把句子切成大量不足 1 秒的碎片并直接丢弃，同一份录音实时只覆盖不到 10% 的音频。v2.1 调整如下（`backend/src/pipeline.rs`）：

| 机制 | 行为 |
|------|------|
| 段内停顿保留 | 语音开始后的静音帧也写入缓冲，送 STT 前裁掉段尾静音；段结束时间不含尾部停顿 |
| 最短段长 | 语音不足 `MIN_SEGMENT_SECS`（3 秒）的段，需停顿达到 `SHORT_SEGMENT_PAUSE_FRAMES`（20 帧 = 2 秒）才切；达到 3 秒后按 `vad_silence_frames` 切 |
| 短碎片合并 | 切段时语音仍不足 1 秒（`min_speech_bytes`）的碎片不再丢弃，保留并与下一段合并转写（中间的长停顿不计入） |
| 文字上下文 | 上一段转写的末尾 100 字作为 Whisper `prompt` 传入；服务端以 4xx 拒绝时自动去掉 `prompt` 重试一次。音频上下文仍为 0.25 秒（更长会导致段首重复转写） |
| 会后自动精转 | 录音结束后自动对 `recordings/{id}.wav` 做离线整文件转写（与手动「重新转写」相同），存为新版本（v2）并作为默认版本，纪要据此生成；实时转写保留为 v1。精转失败或录音缺失时回退到实时转写生成纪要 |
| 重新生成纪要 | `/regenerate` 只使用最新版本的转写，不再混合多个版本 |

精转过程推送与手动重转写相同的 `retranscribe_stage` / `retranscribe_done` 事件，详情页据此显示「正在用完整录音精转」横幅。

## 10. 任务状态与纪要详细程度（v2.2）

详见 [spec-task-status-and-minutes-detail.md](./spec-task-status-and-minutes-detail.md)。要点：

- `AppState.tasks`（内存）记录每场会议正在进行的后台任务；`GET /api/meetings/{id}` 返回 `task: {kind, stage, version, started_at}`（无任务为 `null`），详情页据此恢复横幅。
- 设置键 `llm_minutes_detail`：`concise` / `standard` / `detailed`，缺省为 `detailed`。`minutes` 表新增 `topics`、`decisions`、`key_figures`、`open_questions`、`detail_level` 列（幂等迁移）。
- 详细档输出预算 32000，没有可用内容时用 64000 重试一次；长文本分段不再设上限。
