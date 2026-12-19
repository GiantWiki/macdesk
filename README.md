<div align="center">
  <img src="assets/macdesk.png" width="84" height="84" alt="MacDesk Logo" />
  <h1>MacDesk</h1>
  <p><strong>纯 Rust + DirectComposition 原生渲染的 Windows 10 / 11 液态玻璃桌面外壳与效率套件</strong></p>
  <p>
    <img src="https://img.shields.io/badge/Version-v1.8.2-007aff?style=flat-square" alt="Version v1.8.2" />
    <img src="https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0078D6?style=flat-square&logo=windows" alt="Windows 10/11" />
    <img src="https://img.shields.io/badge/Engine-Pure%20Rust%20%2B%20D3D11%20%2F%20DComp-e45a28?style=flat-square&logo=rust" alt="Pure Rust + DirectComposition" />
    <img src="https://img.shields.io/badge/UI-No%20WebView-34c759?style=flat-square" alt="原生界面，无 WebView" />
    <img src="https://img.shields.io/badge/License-MIT-34c759?style=flat-square" alt="MIT License" />
  </p>
  <p>
    <a href="https://github.com/ibi6/macdesk/releases/latest">下载便携版</a> &nbsp;/&nbsp;
    <a href="#v130-纯-rust-重构亮点">架构飞跃</a> &nbsp;/&nbsp;
    <a href="#核心特性">核心特性</a> &nbsp;/&nbsp;
    <a href="#无线外设电量支持列表">外设电量支持</a> &nbsp;/&nbsp;
    <a href="#快捷键">快捷键</a> &nbsp;/&nbsp;
    <a href="#从源码构建">从源码构建</a>
  </p>
</div>

<br />

MacDesk v1.3.0 完成了从 Electron 到 **纯 Rust + Windows 原生绘图管线（Direct3D 11 + DXGI + DirectComposition + Direct2D 1.1 + DirectWrite）** 的重构。界面运行时不依赖 Chromium、Node.js、WebView2 或 .NET CLR。程序依托 Explorer 提供桌面外壳与效率功能，不替换 Windows 桌面或资源管理器。

默认使用 Windows 内置 **WARP 软件渲染**，也可在设置中切换匹配主显示器的硬件 GPU。界面按需重绘，动画随 DWM 刷新节奏推进；WARP 路径另有动画节流。实际帧率、内存和程序体积随显示器、渲染模式、开启的模块及构建选项变化，不能将历史的 18–26 MB / 180Hz 数字视为当前版本在所有环境下的保证。

> 原 Electron + C# v1.2.0 历史代码完整保留在 [`legacy-electron`](https://github.com/ibi6/macdesk/tree/legacy-electron) 分支。

---

## v1.3.0 纯 Rust 重构亮点

以下为 v1.3.0 发布时期的历史对比，未代表当前版本重新实测的结果。当前社区反馈的核对、修复及待验证项见[社区反馈记录](docs/community-feedback-2026-12-10.md)。

[v1.8.2](docs/releases/v1.8.2.md) 合并了社区贡献（@GiantWiki）：修复 Dock 运行中应用识别、最小化窗口预览、事件枢纽卡死与退出挂起，设置窗口可缩放；[v1.8.1](docs/releases/v1.8.1.md) 修复了偏好设置快速设置页重叠与无法滚动的问题，新增本地 MP4 / GIF 动态壁纸，并精简壁纸画廊为本地高清壁纸。

在「偏好设置 → 更新与关于」中可开关自动检查。开启后，启动约 5 秒时查询 GitHub Releases，检查成功后每 6 小时再查一次，失败会自动重试。选择「稍后」会在后台下载，30 分钟后再次提醒。重启后会先核对版本和官方摘要，再按剩余时间提醒。安装仍需手动确认。

「偏好设置 → AI 显示与排序」可设置额度来源的显隐、顺序、顶栏主来源和显示格式，额度面板内也有「自定义」入口。备忘录、待办、天气和倒数日支持双击编辑；备忘录和待办可分别选择字体、字号及加粗，保存后保留。

偏好设置支持 `Ctrl + K` 全局搜索，输入法预编辑文本也会即时匹配。运行日志页提供配置安全入口，可打开配置目录、恢复上一版 `config.json.bak`，或复制隐藏密钥后的安全 JSON。

| 指标 | Electron v1.2.0 | Pure Rust v1.3.0 |
| :--- | :--- | :--- |
| **便携包体积** | `136.7 MB` | **`< 1 MB`（主程序 ~1.6 MB）** |
| **常驻工作集内存** | `150–260 MB` | **`18–26 MB`（空闲自动回收）** |
| **冷启动速度** | 数秒 | **秒开（毫秒级）** |
| **渲染与动效管线** | Chromium 多进程 | **原生 DirectComposition 180Hz VSync 弹簧物理** |
| **崩溃守护进程** | PowerShell / Node | **独立 `macdesk-guard.exe`（124 KB，零占用监听）** |

---

## 核心特性

| 模块 | 简介 |
| :--- | :--- |
| **程序坞 (Dock)** | 高斯波浪弹簧放大、纯 Rust 高清圆角图标规整、标准 macOS 三区隔离（固定应用 \| 临时运行 \| 系统工具）、程序坞直接拖拽排序、全盘推荐应用一键补全、跨进程前台置顶聚焦、多窗口角标、DWM 实时缩略图预览与最小化窗口画面预览、完整 macOS 右键上下文菜单（支持一键直达任务管理器 / 终端 / 显示桌面 / Windows 设置 / 临时任务栏）与全屏游戏自动避让。 |
| **灵动岛 (Dynamic Island)** | 分翼悬浮 / 顶栏下方 / 顶部刘海三种形态；内置 SMTC 媒体播放控制、番茄专注钟、文件暂存架（支持 OLE 拖出至微信/QQ/桌面）、通知角标与麦克风/摄像头隐私指示灯、音量/亮度 OSD 接管（同时彻底屏蔽 Win10 原生黑框 OSD）。 |
| **顶部菜单栏与控制中心** | 分翼悬浮玻璃顶栏 + 顶/底安全工作区预留（最大化窗口完整露出标题栏与关闭按钮，退出/崩溃自动还原）、实时 CPU/内存/网速/电量/代理延迟/AI 额度显示、控制中心矢量图标快捷磁贴、CoreAudio 主音量与独立应用混音器（滚轮微调 + 百分比显示）、笔记本原生 `\\.\LCD` <1ms 硬件亮度 + 外接屏 DDC/CI、护眼夜览与 Win10 任务栏彻底隐藏。 |
| **系统后台托盘** | 直接读取 Explorer 通知区与溢出区真实 `HICON` 图标（黑白双底精准 Alpha 抠图），自动过滤冗余系统图标；支持**列表 / 网格双视图**、滚轮翻页、**左键唤起窗口 + 右键呼出应用原生托盘菜单**。 |
| **液态玻璃悬浮启动台** | `Alt + F1` 在程序坞上方打开启动台。按应用名或文件名搜索，滚轮翻页，`Enter` 打开高亮项。点 `+` 添加应用，右键可固定到程序坞。 |
| **Win 键极简电源菜单** | 单按 `Win` 键在程序坞正上方弹出极简电源卡片（锁屏 `L` / 睡眠 `S` / 重启与关机二次防误触确认 + 偏好设置 / 换壁纸 / 台前调度 / 显示桌面），原生 `Win+D / Win+E / Win+Shift+S` 等组合键 100% 透传不受影响。 |
| **台前驾驶舱 (Stage Wall)** | `Alt + Space` 全屏星空多窗指挥舱，支持 **空间 / 聚焦 / 连排** 三大视图、真实窗口实时嵌入互动（含金框防越界移动与缩放约束）、退出 100% 无损还原原始桌面布局。聚焦视图在进入时冻结模板：新窗口只填空闲卡位，满后滚动，已有卡片与主窗几何零位移；在「台前与 AI」设置中可选 **单排**（满后滚动）或 **双排**（实际侧窗数超过单排长度后自动展开为两列，两列容量满后再滚动），以及横屏 **主窗在左 / 在右**、竖屏 **主窗在上 / 在下**（两个方向独立设置）。布局按工作区方向自适应：横屏保持主窗 + 侧栏，竖屏（如竖置副屏）改为上下布局——主窗全宽，剩余窗口填双列网格，网格容量满后按行滚动；空间与连排视图也会按横竖屏调整行列。可选 **副屏也进入台前模式**：每个副屏独立打开台前驾驶舱、只管理落在自身显示器上的窗口，并按该副屏分辨率/方向自适应布局。启用后卡片顶部出现「→副屏 / →主屏」按钮：点击会把该窗口移到另一块显示器，由目标驾驶舱接管；窗口关闭台前后还原到转移后的屏幕位置。每次重绘和鼠标点击后都会重新校准驾驶舱与真窗的 Z 序，确保嵌入的主窗不会被驾驶舱表面遮成空白。滚动只改变当前屏的显示偏移，**不会自动把窗口搬到副屏空位**，跨屏搬运只能由用户点按钮触发，避免浏览列表时窗口乱跑。顶部实时展示本地 AI 额度与 Clash/Mihomo 代理延迟。只列出真实桌面窗口，不会为托盘应用生成虚拟窗口卡片；后台驻留的微信 / QQ / Discord 等聊天应用在顶部以图标显示，点击即可唤出真实窗口。Discord 等单窗口应用在窗口可见后收起图标；**QQ 每次点击都会再开一个窗口，因此只要 QQ 仍在运行就保留图标**。鼠标悬停时转发到应用的托盘悬停面板（如 QQ 消息预览），其余托盘应用留在系统托盘。被系统最小化、短暂 cloaked 或意外失去置顶的已挂载真窗会在后续健康检查中自动恢复并重新挂载，不会让聚焦主窗区域一直空白。挂载后会回读真实窗口的置顶状态（系统文件资源管理器等窗口即使 `SetWindowPos` 返回成功也可能被 Windows 静默忽略），置顶未生效时自动退回实时预览兜底。跨屏异步搬运过程中不会因为一帧快照缺失而丢掉目标屏“聚焦主窗”的展示请求。 |
| **AI 额度监控套件** | 自动读取本机 Claude Code、Codex CLI、Antigravity、OMP 会话与额度数据，顶栏紧凑状态条 + 详情监控浮窗 + 桌面小组件联动展示。 |
| **电池与无线外设电量** | 纯 MIT 零驱动冲突原生电量引擎：覆盖本机电池、蓝牙/BLE 键鼠耳机、Xbox/PS5/PS4 手柄及主流 2.4G 接收器外设；支持顶部菜单栏外设胶囊与专属详情面板、macOS 四环「电池与外设」桌面小组件、低于 15% 灵动岛自动低电提醒，以及 2.4G 鼠标浅休眠防闪烁宽限与移动即时唤醒补刷。 |
| **自定义桌面小组件 & 壁纸中心** | 10 款壁纸层（`HWND_BOTTOM`）纯净玻璃桌面小组件（时钟、农历日历、性能环、媒体卡、AI 额度、倒数日、可勾选待办、备忘录、天气、电池与外设）；每张卡片独立右键菜单直选 `1×1 / 2×1 / 2×2` 尺寸、7 色玻璃配色、编辑与锁定防误拖，拖动自动相邻边缘磁吸对齐，小组件库支持连续添加并实时显示桌面数量；内置「壁纸与桌面」画廊，支持本地选图、一键还原、隐藏桌面图标，以及导入本地 MP4 / M4V / MOV / GIF 作为桌面动态壁纸。 |
| **GitHub 更新与实时日志** | 内置零依赖原生 `winhttp.dll` GitHub Releases 检查与一键下载（支持直连 / `gh-proxy` / `ghfast` 镜像加速）、纯内存环形缓冲实时日志终端（按级别高亮、支持 Debug 开关与一键复制脱敏诊断报告）。 |

---

## 无线外设电量支持列表

MacDesk 内置纯 MIT 原生外设电量引擎（无需安装厂商驱动、零冲突、无需管理员权限），当前已支持以下设备类型与协议：

| 类别 | 接入方式 / 协议 | 支持范围与典型设备 |
| :--- | :--- | :--- |
| **本机电池** | Windows 原生电源 API | 笔记本 / 平板本机电池百分比与充电状态 |
| **蓝牙 / BLE 外设** | Windows `CfgMgr32` 原生蓝牙电池节点 | AirPods、Sony、Bose、JBL、MCHOSE 等蓝牙耳机，以及罗技、微软、Keychron、达尔优、狼蛛等支持标准蓝牙 / BLE 电量上报的无线鼠标、键盘与手写笔 |
| **罗技 Logitech 2.4G** | HID++ 2.0（`VID 0x046D`） | Lightspeed / Logi Bolt / Unifying 接收器及有线 HID++ 2.0 键鼠（如 GPW / Superlight、G304 / G305、MX Master、MX Keys 等） |
| **雷蛇 Razer 2.4G** | 标准 90B HID Feature Report（`VID 0x1532`） | 支持标准雷蛇 HID 协议的 2.4G 无线鼠标、键盘与耳机（如毒蝰 Viper、炼狱蝰蛇 DeathAdder、巴塞利斯蛇 Basilisk 等） |
| **CompX 方案 2.4G 键鼠** | 原生 HID Report `0x08` / `0x13`（`VID 0x3554`） | 采用 CompX 主控的 2.4G 无线鼠标与 2.4G 三模无线机械键盘 |
| **狼蛛 AULA / CompX-CB** | 33B HID 协议（`VID 0x089D / 0x088D`） | AULA SC580 及同方案 2.4G / 有线鼠标 |
| **无线游戏手柄** | 原生 `XInput` + Sony HID 被动读取 | Xbox One / Series X\|S 无线手柄、Sony PS5 DualSense / DualSense Edge、PS4 DualShock 4（有线及蓝牙） |

> 说明：普通无电池的有线鼠标/键盘不会出现在电量列表中；2.4G 无线鼠标进入短时省电浅休眠时，只要接收器仍在位，MacDesk 会保持 5 分钟宽限在线并在鼠标移动时自动唤醒补刷。若你的私有 2.4G 外设暂未支持，欢迎在 [Issues](https://github.com/ibi6/macdesk/issues) 留言设备型号与 VID/PID。

---

## 快速开始

### 直接下载便携版（推荐）

前往 [Releases 最新版本](https://github.com/ibi6/macdesk/releases/latest) 下载 **`MacDesk-1.8.2-x64-Portable.zip`**（仅支持 Windows 10 / 11 64 位，解压即用，无需安装任何运行库）：

1. 解压压缩包，双击运行 **`macdesk.exe`** 即可启动。
2. 正常退出时自动完整恢复 Windows 原生任务栏与色温；若遇到异常退出，`macdesk-guard.exe` 会在毫秒内自动复原，也可随时双击同目录的 **`恢复Windows任务栏.bat`** 手动还原。

> 若首次运行弹出 Windows SmartScreen 提示（开源项目未购买商业代码签名证书），点击「更多信息」→「仍要运行」即可。

---

## 使用技巧

以下改进已进入 v1.8.2 便携版，可从当前源码构建体验。

- **找回偏好设置**　关闭顶栏和程序坞后，右键单击任意桌面小组件，选择「MacDesk 偏好设置…」。如果桌面上也没有小组件，MacDesk 运行时再双击一次 `macdesk.exe` 就能打开设置。也可直接运行 `macdesk.exe --settings`。这些操作会保留原有的显示设置。

- **启动台**　用空格分隔多个关键词，名称或文件名完全匹配的应用排在前面。用方向键选择应用，`Page Up` 和 `Page Down` 翻页，`Home` 和 `End` 跳到首尾。按 `Enter` 打开高亮的应用。有搜索内容时，按 `Esc` 清空搜索，再按一次关闭。
- **待办清单**　双击小组件，点事项文字修改。按 `Enter` 应用，按 `Esc` 取消本次修改。点圆圈切换完成状态，点箭头排序。按 `Ctrl + Enter` 或点「完成保存」写入清单。每张清单支持 32 项，满额时编辑器会保留草稿，删除一项或清理已完成项后即可继续添加。旧清单中超出 32 项的部分只保留文字和重要标记。
- **倒数日**　按 `YYYY-MM-DD` 填写日期。无效日期无法保存，旧卡片若显示「日期无效」，双击即可修改。新卡片默认指向下一年元旦，目标日当天显示「今天」。
- **快捷键**　录制或重新启用时，如果组合键已被 MacDesk 的其他功能占用，设置页会提示冲突并保留原设置。可以直接重录，或关闭占用项。支持录制 `Win + 任意按键`，已录制的组合会优先于对应的 Windows 原生动作。全局快捷键暂停期间也可以编辑。检查范围包括窗口管理快捷键，未覆盖其他软件的按键占用。
- **动态壁纸**　壁纸页可导入本地 MP4 / M4V / MOV 视频或 GIF 动图，在桌面图标后方循环播放；支持「更换动态壁纸」「停止播放」，启动时自动恢复，退出时自动停止。
- **高清壁纸**　壁纸画廊已移除纯色渐变预设，展示本地 2K / 4K / 6K 高清壁纸；将图片或动图放入 `%APPDATA%\MacDesk-RS\wallpapers` 即可出现在画廊中。
- **最小化窗口预览**　把窗口最小化后，鼠标悬停在程序坞对应图标上即可看到该窗口的最小画面，点击即恢复；无法取到画面的程序（部分 UWP / 受保护窗口）会自动回退到 DWM 缩略图。若不想让 MacDesk 截取窗口画面，可在「偏好设置 → 外观与通用」关闭「最小化窗口截图预览」。
- **设置窗口缩放**　偏好设置窗口可拖动边缘或右下角调整大小，尺寸会被记住；左侧列表与右侧页面支持滚轮和拖动右侧滚动条。- **中文输入**　选中文字后开始拼音输入，取消选词会保留原文，确认后才替换。粘贴空白内容也会保留原文。
- **偏好设置搜索与配置安全**　在设置窗口按 `Ctrl + K`，用关键词定位页面；结果支持方向键和 `Enter` 跳转。运行日志页的「配置安全」会自动保留上一版配置，复制按钮只导出隐藏密钥后的 JSON，完整配置可在「配置目录」中自行备份。

## 快捷键

| 快捷键 | 功能 |
| :--- | :--- |
| `Win`（单按） | 在程序坞正上方弹出 / 收起极简电源与快捷菜单（可在设置中切换） |
| `Alt + F1` | 打开 / 关闭液态玻璃悬浮启动台 (Launchpad) |
| `Alt + Space` | 打开 / 关闭台前驾驶舱 (Stage Wall) |
| `Alt + \`` | 打开居中应用切换器 (App Switcher) |
| `Alt + Shift + C` | 启动 9x9 放大镜屏幕取色器（点击复制 `#RRGGBB`） |
| `Alt + T` | 临时显示 / 隐藏 Windows 原生任务栏 |
| `Win + A` | 快速打开 / 收起控制中心（保留 `Win+D/E/R/Shift+S` 等原生组合键） |
| `Ctrl + Alt + 方向键 / C / Enter` | 窗口半屏贴合 / 黄金居中 / 铺满工作区 |
| `Ctrl + Alt + T` | 置顶 / 取消置顶当前活动窗口 |

---

## 从源码构建

### 环境要求
- Windows 10 / 11 (x64)
- Rust stable toolchain (`x86_64-pc-windows-msvc`) + Visual Studio Build Tools / Windows SDK

### 编译与测试
```powershell
git clone https://github.com/ibi6/macdesk.git
cd macdesk

# 运行全部单元测试
cargo test --workspace

# 构建优化后的 Release 版本
cargo build --workspace --release

# 运行（产物位于 target\release\macdesk.exe 与 macdesk-guard.exe）
.\target\release\macdesk.exe
```

---

## 项目结构

```text
macdesk/
├── Cargo.toml                     # Rust 5-Crate Workspace 配置
├── assets/                        # 应用图标 (macdesk.png / macdesk.ico)
├── tools/
│   └── 恢复Windows任务栏.bat       # 一键应急恢复任务栏与色温脚本
└── crates/
    ├── macdesk-core/              # 配置持久化、高斯波浪/弹簧物理、农历、AI 额度解析、纯内存环形日志
    ├── macdesk-win32/             # Win32/COM/WinRT 原生系统桥接（任务栏/托盘/音频/亮度/媒体/热键/壁纸/更新）
    ├── macdesk-gfx/               # D3D11 + DXGI + DirectComposition + Direct2D 1.1 + DirectWrite 渲染引擎
    ├── macdesk-guard/             # 124 KB 独立崩溃守护进程（异常退出瞬间还原任务栏与色温）
    └── macdesk-app/               # 主进程与全部原生视图（Dock / 菜单栏 / 灵动岛 / 启动台 / 驾驶舱 / 小组件 / 设置）
```

---

## License

[MIT](LICENSE)
