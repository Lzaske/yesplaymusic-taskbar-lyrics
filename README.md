# 任务栏歌词（Taskbar Lyrics）

为 [YesPlayMusic](https://github.com/qier222/YesPlayMusic)（3.1.0+ 插件系统）编写的任务栏歌词插件。播放音乐时，在 Windows 任务栏空白区域叠加显示当前歌词，随播放进度即时切换。

> 本仓库基于 [sivx95/ypm-plugin-taskbar-lyrics](https://github.com/sivx95/ypm-plugin-taskbar-lyrics) 修改：补充 Windows 11 任务栏适配、浅色任务栏配色、字体 / 颜色设置与更通用的多机型定位逻辑。

## 特性

- 精确贴合任务栏空白区：UIA 实测按钮后按水平连续性分簇（不依赖按钮语言/类名），自动避开开始按钮、任务图标、两侧独立小组件（Win11 天气、Win10 新闻和兴趣）与托盘；同时并集经典 HWND 结构，兼容 ExplorerPatcher / StartAllBack 等替换壳
- 浅色 / 深色任务栏自动适配：实测任务栏背景亮度，浅色主题下切换为近黑字，避免白字看不清；采样失败时回退系统主题设置
- 字体与颜色可调：内置微软雅黑 / 等线 / 宋体 / 黑体 / 楷体 / 仿宋等字体预设，可填任意已安装字体名；颜色支持自动、纯白、纯黑与多种预设，也能填 #RRGGBB 自定义
- 字重与描边可调：细体 / 常规 / 半粗 / 粗体；描边在文字外圈加 1px 反色描边，任务栏背景花哨时保持可读，「自动」仅在对比度不足时启用
- 长句处理：超出可用宽度时可自动缩小（下限 70%）、手动缩小（下限 50%）、横向滚动（速度可调）或直接截断
- 双行模式：当前行 + 翻译行（有翻译时）或下一句；单行模式：仅当前行
- 当前行全亮、辅行 70% 亮度，无动画即时切换，无重影
- 跟随系统 UI 字体（读取菜单字体），ClearType 自然渲染，Per-Monitor V2 DPI 适配，字号与间距按屏幕 DPI 缩放
- 主行字号 12–28 可调，副行自动缩放
- 支持主 / 副屏幕、任务栏左右区域、内容自动/左中右对齐、边缘渐隐；居中 / 靠左布局、顶部任务栏、副屏仅时钟任务栏均可用；选中一侧没有空间时自动退到另一侧
- 无歌词时可隐藏或显示「歌名 - 歌手」
- 渲染端为独立轻量进程（约 330 KB，静态链接），随插件自动启停、崩溃自动重启

## 安装

1. 打开 YesPlayMusic → 设置 → 插件 → 「安装插件」
2. 粘贴本仓库地址 `github.com/Lzaske/yesplaymusic-taskbar-lyrics`，YPM 会自动下载最新 Release 的 zip 附件安装

也可以从 [Releases](../../releases) 下载 zip 后走「从 .zip 文件安装…」（或解压后走「从本地文件夹安装…」）。

> 如果通过仓库地址安装时提示 GitHub 请求过于频繁（匿名 API 限流），请直接下载 Release zip 走「从 .zip 文件安装…」；插件清单 `plugin.json` 必须为 UTF-8（无 BOM）。

> 首次使用：本插件会启动内置渲染进程 `renderer/lyric-relay.exe`，安装或加载时请在权限弹窗勾选「允许运行本机程序」，然后重新加载插件。

## 设置项

| 设置 | 说明 |
| --- | --- |
| 屏幕 | 主屏幕 / 副屏幕（加载时会 toast 提示检测到的屏幕列表） |
| 任务栏区域 | 歌词条位于任务栏图标块的左侧或右侧 |
| 内容对齐 | 歌词文本左 / 中 / 右对齐，超宽部分沿对侧边缘渐隐 |
| 显示模式 | 双行（当前行 + 辅行）/ 单行 |
| 显示翻译 | 双行模式下是否优先显示当前行翻译 |
| 字号 | 主行字号 12–28，副行 = 主行 - 2 |
| 字体 / 自定义字体名 | 内置常用字体预设，也可填任意已安装字体名 |
| 歌词颜色 / 自定义颜色 | 自动跟随任务栏深浅，也可选预设色或填 #RRGGBB |
| 字重 | 细体 / 常规 / 半粗 / 粗体 |
| 文字描边 | 自动（对比度不足时启用）/ 开 / 关 |
| 长句处理 | 自动缩小 / 缩小 / 横向滚动 / 截断 |
| 滚动速度 | 仅横向滚动时有效，像素/秒，默认 40 |
| 无歌词时 | 隐藏 / 显示「歌名 - 歌手」 |

## 从源码构建

需要 Rust 工具链（`rustup`，GNU 或 MSVC 均可）：

```powershell
.\build.ps1      # 编译渲染端 -> renderer\lyric-relay.exe
.\package.ps1    # 构建并打包 -> dist\yesplaymusic-taskbar-lyrics-v{version}.zip
```

`package.ps1` 产出的 zip 即 YPM 插件安装包（`plugin.json` 在根部，含 `renderer/lyric-relay.exe`）。

> `plugin.json` 必须是 UTF-8（无 BOM）：YesPlayMusic 3.2+ 用 Go 的 `encoding/json` 读取清单，带 BOM 会被判为无效 JSON，表现为无法导入、或插件不加载。`package.ps1` 与 CI 都会校验这一点。

推一个 `v*` 标签即可触发 GitHub Actions 自动构建、打包并发布 Release（见 `.github/workflows/release.yml`）；工作流会校验 `plugin.json` 的版本与标签一致，也可在 Actions 页面手动触发，只产出构建产物、不发布。

## 目录结构

```
├── plugin.json      # 插件清单（设置项、权限声明）
├── index.js         # 桥接层：读取播放页歌词/状态/设置，POST 到本机回环 HTTP
├── icon.png         # 插件图标
├── renderer/
│   ├── src/main.rs  # 渲染端（Rust + windows-rs，GDI 分层窗口）
│   ├── Cargo.toml
│   └── build.ps1 / package.ps1 用到的产物 lyric-relay.exe（不入库）
├── build.ps1
└── package.ps1
```

## 工作原理

- `index.js` 通过 YPM 插件 API（`host.player.lyrics()` / `lyricsChanged` / `playback`）拿到歌词快照与播放状态，连同用户设置一起以换行分隔 JSON 形式 POST 到 `127.0.0.1` 的本机回环端口（首选 47823，被占用时渲染端改用系统分配端口，并在启动握手中告知插件）
- 渲染端 `lyric-relay.exe` 是本地回环 HTTP 服务 + 分层透明点击穿透窗口：DIB 上绘制文字（可选反色描边）→ 按预乘 alpha 合成并做边缘渐隐 / 横向滚动 → `UpdateLayeredWindow` 提交
- 渲染端只监听 127.0.0.1，不联网、不缓存歌词内容

## License

[MIT](LICENSE)
