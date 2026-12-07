# Lumine2 Rust Client

Windows 实时客户端提供桌面和命令行入口。桌面版可在 macOS 上分析已有截图。内置游戏提示词和默认配置随程序打包。

## Windows 启动

解压后双击 `lumine2-desktop.exe`。界面提供以下模式。

| 模式 | 使用方法 |
| --- | --- |
| **Live · Lumine** | 启动官方 SASH Server，填写连接地址，选择游戏及窗口，填写任务后启动。客户端通过 `/health` 获取 Instant 或 Adaptive Thinking 模式，通过 `/reset` 开始会话。 |
| **Live · Vision API** | 选择 Windows 游戏窗口，填写视觉 API Key 和任务。默认连接 Gemini 3.5 Flash-Lite，每轮执行一个短动作。 |
| **Live · Vision Agent** | 用同一视觉 API 运行带任务记忆的客户端。界面显示当前子目标及每轮动作。 |
| **Screenshot** | 选择已有的 PNG、JPEG 或 WebP 截图，填写游戏名和任务。界面显示建议动作和耗时。 |

实时会话可以用界面的 **Stop**、`Ctrl+F12` 或命令行的 `Ctrl+C` 停止。窗口失焦时松开客户端按下的键；过期的视觉 API 动作会被丢弃。

## 命令行迁移

把 `python run.py` 换成 `lumine2-client.exe`。原版的游戏、任务、进程名、服务地址、倒计时、步数上限、日志、自适应续接、显示器、截图大小和鼠标接管配置均有对应入口。省略游戏名时可以在终端中选择。

```powershell
.\lumine2-client.exe --game cyberpunk_2077_cn --process-name Cyberpunk2077.exe `
  --model-api-url http://localhost:8000 --instruction "根据画面提示继续当前任务" --max-steps 20
```

```powershell
.\lumine2-client.exe --vision-api --game "明日方舟：终末地" --vision-screenshot .\endfield.png `
  --instruction "识别当前画面的交互键。没有提示时等待。"
```

原版服务读取 `MODEL_API_URL` 或 `MODEL_BASE_URL`，也接受 `MODEL_NAME`、`MODEL_API_KEY`、`MODEL_TIMEOUT` 和 `MODEL_MAX_TOKENS`。视觉 API 读取 `GEMINI_API_KEY`，或使用 `VISION_API_URL`、`VISION_API_MODEL` 和 `VISION_API_KEY` 指定兼容的 HTTPS Chat Completions 服务。可以使用环境变量、在程序旁放置 `.env`，或者在桌面界面为本次会话输入。桌面端输入的 Key 只保存在当前进程的内存里。

可以通过 `--config` 指定原有 `config.json`。在工作目录下放置 `prompts/games/` 可增加或覆盖游戏预设，`prompts/modes/` 可覆盖原版的模式模板。默认将实时会话写入 `execution_data/`，并为 Lumine 服务单独保存服务器配置日志。默认直接用 WGC 捕获游戏窗口，`--no-crop-window --monitor-index <编号>` 可改为捕获整块显示器。

## 客户端记忆与动作回放

在 Windows CLI 使用 `--vision-api --vision-agent` 启用 Agent 模式。客户端在捕获线程上按约 5 Hz 采样，保留最近 24 秒、最多 120 张游戏画面。会话还保留最多 15 个里程碑，每个包含当时的截图、子目标、进度说明和对应动作。截图和会话记忆存放在进程内存中。

默认向 API 发送当前帧和最多 8 张历史截图，历史截图从里程碑和 24 秒窗口中选取。可在桌面高级设置调整 **Historical images per request**，或用 `--vision-history-images <0–135>` 调整。设为 `0` 时，仍发送当前帧和文字历史。图片预算以 Base64 编码后的字节计算，上限约 16 MB。更高的历史帧预算也会增加请求量和模型延迟。

API 返回当前子目标、画面已确认的里程碑和最多四段动作。Rust 按 30 Hz 执行这些动作，每轮最长约 800 毫秒，执行后等待新画面再判断结果。过期回复、明显场景变化、失焦和停止都会取消动作并释放按键。

从仓库根目录回放内置的三步开门任务。回放读取人工构造的截图和模拟回复，输出每轮目标和计划执行的按键。

```sh
cargo run --locked --manifest-path client-rust/Cargo.toml --bin lumine2-client -- \
  --vision-replay client-rust/tests/fixtures/door/replay.json
```

二进制包也附带同一回放。解压后，在 Windows 运行 `./lumine2-client.exe --vision-replay fixtures/door/replay.json`，在 macOS 运行 `./lumine2-client --vision-replay fixtures/door/replay.json`。

使用同一任务分别运行 **Live · Vision API** 和 **Live · Vision Agent**，每次指定不同的 JSONL 日志。以下命令对照两份日志的 API 请求数、动作状态、延迟和服务返回的 token 用量。

```sh
cargo run --locked --manifest-path client-rust/Cargo.toml --bin lumine2-client -- \
  --vision-compare execution_data/baseline.jsonl execution_data/agent.jsonl
```

`complete` 表示模型根据当前截图报告任务完成。真机评测时应对照游戏画面核实任务结果。

## 从源码构建

从仓库根目录运行以下命令。构建使用 Rust 工具链，Windows 实时模式使用 Windows Graphics Capture 和 Win32 键鼠输入。CLI-only 构建可加 `--no-default-features --bin lumine2-client`。

```sh
cargo build --locked --release --manifest-path client-rust/Cargo.toml --bins
cargo test --locked --manifest-path client-rust/Cargo.toml --all-targets
```

测试覆盖 Lumine 的动作解析、Instant 和 Adaptive Thinking 的 HTTP 会话、截图缩放、内置提示词和模拟实时输入。首次在 Windows 真机使用时，先限制为几步，检查窗口截图、按键释放和停止，再扩大任务范围。
