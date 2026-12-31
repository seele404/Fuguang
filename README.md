# 浮光 · Fuguang

Windows 原生速记与复盘，配套自托管服务和手机 PWA。单用户，默认仅在本机存储。

## 给产品设计者与 AI 协作者

开始迭代前先读 [AGENTS.md](AGENTS.md)。下面是 v2 设计与提示词，功能状态以当前代码和实际验证为准。没有自动读取仓库说明的助手，请把 [接手提示词 A](docs/v2/06-prompts.md) 与相关文件一同提供给它。

[产品纲领](docs/v2/01-product.md) · [收录与复盘](docs/v2/02-experience.md) · [外部 AI 与 MCP](docs/v2/03-memory.md) · [工程路线](docs/v2/04-engineering.md) · [决策与验收](docs/v2/05-decisions.md) · [提示词库](docs/v2/06-prompts.md) · [美术纲领](docs/v2/07-art-direction.md)

## 桌面主题

打开左下角「设置 → 外观主题」即可切换夜墨白梅、晨纸海棠、窗外树影、秋夜银杏、纯净深色与纯净浅色。点击即生效并保存在本机，不会保存未确认的连接表单或触发同步。新安装默认「晨纸海棠」。只存有明暗偏好的旧配置保留对应的纯色外观。主界面标题栏保持纯净，不放置主题开关；搜索和复盘时隐藏装饰，速记浮窗沿用当前配色。

## PowerShell

克隆仓库后在根目录执行。首次编译需要 Rust stable 和可用的 Windows C 工具链，后续自动复用 Cargo 缓存。

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\start.ps1
```

也可以给脚本追加 server、desktop 或 verify 参数。默认同时启动桌面端和前台服务器。首次在终端复制 Token，在左下角设置填写 http://127.0.0.1:8787 与 Token，保存并同步。服务端数据默认在项目 data 下，桌面位于 %LOCALAPPDATA%\Fuguang。两端共享一个服务即可，不要共用同一数据库文件。

有完整 MSVC + Windows SDK 时可用默认 Rust 工具链。若使用本机的 MSYS2 MinGW64 和 GNU Rust，执行以下命令，启动脚本会检测该组合。

```powershell
powershell.exe -NoProfile -Command { rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal --component rustfmt }
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\start.ps1 verify
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\deploy\smoke.ps1
```

已编译时也可直接运行 target\release 里的两个 exe。服务端默认监听环回地址，Ctrl+C 结束。使用其他电脑前检查显卡 OpenGL 驱动。桌面使用 Slint Winit + FemtoVG，系统字体 Microsoft YaHei UI。

## 操作

- Alt+Q 尝试复制前台选区，没有选区时拾取剪贴板图片或文字。Alt+W 打开速记，Enter 保存，Esc 取消。自动 Ctrl+C 可能触发当前软件自己的复制行为，请避开敏感窗口。支持标准剪贴板格式，应用私有对象及延迟渲染内容可能无法完整还原。
- 双击托盘图标打开主窗口，托盘菜单退出。搜索、标签和来源筛选共用本机 SQLite。批注和标签编辑后回车或点保存。点击图片查看大图，再次点击返回。
- 开始复盘后用左右方向键切换，N 写批注，Enter 保存，E 归档，D 软删除，Esc 返回。
- 配置独立备份目录即可输出 UUID.md 和 assets。软删除同步后会移除对应 Markdown，图片保留。目录用于单向导出，外部编辑不会导回。离线可继续使用桌面，写入及定时任务触发同步。
- 服务端接收 JPEG、PNG、WebP，长边超过 2560 像素时缩小后转 WebP，缩略图长边 360 像素。原始文件另行保留。

## 目录

| 路径 | 内容 |
| --- | --- |
| crates/fuguang-core | Note、SQLite WAL、FTS5、游标、图片和 Markdown |
| crates/fuguang-server | Axum、Tokio、REST、内嵌 HTML 与分享目标 |
| crates/fuguang-desktop | Slint 界面、Win32、托盘热键、同步线程 |
| deploy | systemd、Caddy、验证脚本与移动端接入 |

详见 [Linux、Android 与 iPhone 指南](deploy/README.md)。
### 托盘启动与验收

在 PowerShell 运行 `powershell.exe -NoProfile -Command { & .\target\release\fuguang-desktop.exe --tray }` 可延迟创建 GPU 窗口。双击托盘图标打开主界面。常见终端窗口直接读取剪贴板，以免模拟 Ctrl+C 中断命令。列表每页 12 条。

构建后通过 `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\deploy\smoke.ps1 -Tray` 测试托盘同步与导出，参数换为 -Desktop 验证主窗口。测试使用临时数据与本机端口 19857。
