# Lumine2 Rust Client

Windows 实时客户端提供桌面和命令行入口。桌面版可在 macOS 上分析已有截图。内置游戏提示词和默认配置随程序打包。

## Windows 启动

解压后双击 `lumine2-desktop.exe`。界面提供三种模式。

| 模式 | 使用方法 |
| --- | --- |
| **Live · Lumine** | 启动官方 SASH Server，填写连接地址，选择游戏及窗口，填写任务后启动。客户端通过 `/health` 获取 Instant 或 Adaptive Thinking 模式，通过 `/reset` 开始会话。 |
| **Live · Vision API** | 选择 Windows 游戏窗口，填写视觉 API Key 和任务。默认连接 Gemini 3.5 Flash-Lite，每轮执行一个短动作。 |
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

## 从源码构建

从仓库根目录运行以下命令。构建使用 Rust 工具链，Windows 实时模式使用 Windows Graphics Capture 和 Win32 键鼠输入。CLI-only 构建可加 `--no-default-features --bin lumine2-client`。

```sh
cargo build --locked --release --manifest-path client-rust/Cargo.toml --bins
cargo test --locked --manifest-path client-rust/Cargo.toml --all-targets
```

测试覆盖 Lumine 的动作解析、Instant 和 Adaptive Thinking 的 HTTP 会话、截图缩放、内置提示词和模拟实时输入。首次在 Windows 真机使用时，先限制为几步，检查窗口截图、按键释放和停止，再扩大任务范围。
