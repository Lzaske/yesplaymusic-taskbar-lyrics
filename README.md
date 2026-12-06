# 任务栏歌词（Taskbar Lyrics）

为 [YesPlayMusic](https://github.com/qier222/YesPlayMusic)（3.1.0+ 插件系统）编写的任务栏歌词插件。播放音乐时，在 Windows 任务栏空白区域叠加显示当前歌词，随播放进度即时切换。

## 特性

- 精确贴合任务栏空白区：自动避开开始按钮、任务图标与托盘区（递归实测窗口句柄，兼容 ExplorerPatcher / StartAllBack 等替换壳）
- 双行模式：当前行 + 翻译行（有翻译时）或下一句；单行模式：仅当前行
- 当前行全亮、辅行 70% 白，无动画即时切换，无重影
- 跟随系统 UI 字体（读取菜单字体），ClearType 自然渲染，Per-Monitor V2 DPI 适配
- 主行字号 12–28 可调，副行自动缩放
- 支持主 / 副屏幕、任务栏左右区域、内容左中右对齐、边缘渐隐
- 无歌词时可隐藏或显示「歌名 - 歌手」
- 渲染端为独立轻量进程（约 330 KB，静态链接），随插件自动启停、崩溃自动重启

## 安装

1. 打开 YesPlayMusic → 设置 → 插件 → 「安装插件」
2. 粘贴本仓库地址 `github.com/sivx95/ypm-plugin-taskbar-lyrics`，YPM 会自动下载最新 Release 的 zip 附件安装

也可以从 [Releases](../../releases) 下载 zip 后走「从本地文件夹安装…」。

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
| 无歌词时 | 隐藏 / 显示「歌名 - 歌手」 |

## 从源码构建

需要 Rust 工具链（`rustup`，GNU 或 MSVC 均可）：

```powershell
.\build.ps1      # 编译渲染端 -> renderer\lyric-relay.exe
.\package.ps1    # 构建并打包 -> dist\ypm-plugin-taskbar-lyrics-v{version}.zip
```

`package.ps1` 产出的 zip 即 YPM 插件安装包（`plugin.json` 在根部，含 `renderer/lyric-relay.exe`），发布时作为 GitHub Release 附件上传即可。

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

- `index.js` 通过 YPM 插件 API（`host.player.lyrics()` / `lyricsChanged` / `playback`）拿到歌词快照与播放状态，连同用户设置一起以换行分隔 JSON 形式 POST 到 `127.0.0.1:47823`
- 渲染端 `lyric-relay.exe` 是本地回环 HTTP 服务 + 分层透明点击穿透窗口：DIB 上绘制白字 → 像素 pass 消彩边并做边缘渐隐 → `UpdateLayeredWindow` 合成
- 渲染端只监听 127.0.0.1，不联网、不缓存歌词内容

## License

[MIT](LICENSE)
