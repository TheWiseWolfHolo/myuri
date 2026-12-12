<p align="center">
  <img src="docs/icon.png" width="96" alt="Myuri">
</p>

<h1 align="center">Myuri 缪里</h1>

<p align="center">
  选中内容，按住鼠标右键，挑一个助手。<br>
  一个原生的 Windows 桌面 AI 助手，用 Rust 和 GPUI 写成。
</p>

<p align="center">
  <a href="https://github.com/TheWiseWolfHolo/myuri/releases/latest"><img src="https://img.shields.io/github/v/release/TheWiseWolfHolo/myuri?label=下载" alt="下载"></a>
  <a href="https://github.com/TheWiseWolfHolo/myuri/actions/workflows/ci.yml"><img src="https://github.com/TheWiseWolfHolo/myuri/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011-0078D4" alt="Windows 10 / 11">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="Apache-2.0"></a>
</p>

<p align="center">
  <img src="docs/panel.png" width="370" alt="助手面板">
</p>

## 它做什么

选中一段文字，按住右键，移到翻译或解释上松手。短回答在原应用旁边出现，继续滚动原文就能把它收起。需要追问时展开同一份结果，已有请求继续运行。也可以用键盘唤出面板，选空白提问、剪贴板或文档材料。

给「沿用上次动作」和「召回即时结果」设好快捷键，就能连续读文章。每次主动提供新选区，沿用上一次选中的助手。前几段原文和回答不会自动加入下一段。

## 功能

**唤出**

- 按住右键约 0.2 秒唤出面板，时长可调；短按和右键拖动照常工作
- 默认用 `Alt+Space` 唤出，面板有即时结果时用 `Ctrl+R` 召回，`Ctrl+F` 搜索、`Ctrl+N` 空白提问、`Ctrl+V` 主动使用剪贴板、`Ctrl+M` 添加材料
- 可单独设置直达翻译、解释、剪贴板 OCR 等快捷键。普通短按不预读正文
- 优先读取选区，必要时才模拟复制。遇到受保护格式、焦点变化或检测到新的复制，停止相应的读取或还原。无法确认选区时可手动复制，再用剪贴板入口
- 全屏程序和指定程序里自动让路

**助手**

- 每个助手有自己的提示词、模型、思考强度、图标和出现条件。展开窗口设置可调整初始尺寸、置顶和空闲失焦关闭
- 按内容类型筛选：有的助手只在选中图片时出现，有的只在选中文件时出现
- 用正则把匹配的助手排到最前；面板里支持拼音首字母搜索和数字键直选
- 自带翻译、润色、解释、总结、OCR、文档问答等七个助手。升级保留已有提示词，可在设置中查看新版与原稿的差异
- 目标语言、表达偏好和术语可以统一配置。临时术语只供同一翻译助手和接收方使用，有效期 30 分钟
- 文档可选择多个片段、UTF-8 文本行和 PDF 页。扫描页可用本机 Windows OCR 识别，先校对再提交。发送所选内容与编号，不自动附上整个文档或本地路径

**对话窗口**

- 流式 Markdown，支持追问、停止、复制、编辑任意消息、从任意一轮重试、删除单条消息以及一键清空上下文开新对话
- 代码块可以直接复制源码。表格支持选格、核对疑点、局部修改和复制 TSV。聊天与历史灯箱可拖选裁区，`Ctrl+C` 仍复制整图
- 模型分享思考过程时，折叠显示在回答上方，写明想了多久
- 模型选择器分为「对话」「生图」「语音」，按 `Ctrl+M` 快速开关。生成过程中也能直接切换模型和思考强度（不中断当前回复），在选择器里可直接收藏模型或设为全局默认、本助手默认、默认生图与默认语音
- 选生图模型后，输入框下方显示对应的尺寸、分辨率、质量和格式。选中的图片或 `Ctrl+V` 粘贴的图片可以做参考图，也可以在生成结果上点「改图」
- 麦克风听写进输入框，对话回复可以朗读或保存音频。选语音合成模型后，输入文字即可生成带播放按钮的音频卡片，音频保存在用户「音乐」文件夹的 `Myuri` 子目录
- 即时结果默认不存入历史。单独展开或召回不会保存，继续发送后整段对话才会保存。完整对话保存到本机，在「历史」里搜索、重读、接着聊。点击回复下的型号查看输入范围、请求参数、服务返回的用量及可用的参考价格
- 输入区可切换追问与新材料。选「改要求」复用原材料并重新指定处理方式。「解释」和「文档问答」未挂载工具与技能时可以拟一份缺陷草稿，核对后再发送。润色可逐处采纳、比较和复制，支持从 VS Code 选区入口确认应用。结果未知时不会自动重新提交

**工具**

- MCP：本地程序（标准输入输出）和远程 HTTP 服务都能接，四种对话协议下都能调用
- 先在「工具」里核对已保存的服务版本并允许接入。调用时再核对工具、参数与结果接收方。大段结果可以选择只发前 1500 字或不发送。停用后禁止后续调用
- Skills：把带 `SKILL.md` 的文件夹放进技能文件夹，助手在需要时自己读取
- 每个助手单独勾选它能用的服务和技能

**渠道与模型**

- 四种对话协议：OpenAI Chat Completions、OpenAI Responses、Anthropic Messages、Gemini
- Gemini 对话与生图支持 Vertex AI 服务账号登录
- 五种生图接口：OpenAI、Gemini、xAI、EvoLink、WaveSpeed
- 语音识别和合成支持 ElevenLabs、Soniox、OpenAI。ElevenLabs 可拉取音色，修改音色、语速和稳定度后直接试听草稿
- 对话、生图、语音各自保存渠道和密钥，三页可以使用相同的渠道 ID
- 一个渠道可以存多把密钥，各自备注和停用；明确拒绝时换下一把、轮流用、同一对话固定一把，三种策略
- 一键拉取渠道的最新模型列表。可以搜索、勾选或复制模型 ID，也可以追加新增模型。仅完整清单允许同步移除
- 在设置「通用」页或命令行更新 models.dev 目录。在对话和生图渠道的「从 models.dev 同步」面板按厂商浏览模型，查看上下文、视觉、思考、工具调用和价格，再勾选加入或复制 ID
- 渠道和模型自动配上厂商图标，也可以自己指定图标名、图片或网址

**设置**

- 完整的设置窗口：新建、改名、删除、拖动排序、搜索、分组折叠
- 配置是几个带注释的 TOML 文件，手改也行，保存立即生效，写错了会提示哪里有问题
- 渠道密钥保存在 Windows 凭据管理器里。手动写进自定义请求头或 MCP 环境变量的值会留在对应配置文件中
- 备份与同步支持本地文件和 WebDAV。新备份使用密码认证加密整包，历史和渠道密钥可选。恢复前先预览，插件与本机授权不随备份迁移

<p align="center">
  <img src="docs/settings.png" width="760" alt="设置窗口">
</p>

## 安装

1. 到 [Releases](https://github.com/TheWiseWolfHolo/myuri/releases/latest) 下载 `Myuri-windows-x64.zip`，完整解压到同一目录。保留与程序同级的 `plugins` 目录。
2. 运行 `myuri.exe`，托盘里会出现图标。再次打开程序会唤出设置窗口。
3. 左键点托盘图标打开设置，在「对话」里点 `+` 新建一个渠道：填接口地址、选请求格式、粘贴密钥、拉取模型列表。
4. 可在保存时将首个模型设为全局默认，也可在「通用」页选择。
5. 随便选中一段文字，按住右键。

需要 64 位的 Windows 10 或 11。想开机启动，在设置「通用」页打开「开机自启」，或在托盘右键菜单里勾选。
「通用」页也显示当前版本，并可检查 GitHub 上的正式版本。

## 使用本地适配

标准聊天支持 Chat Completions、Responses、Anthropic Messages 与 Gemini。需要厂商特定处理时，在渠道页的「适配」旁点「更换」，搜索名称或 ID。使用从 New API 转换的聊天适配时，点「从适配选择型号」查看离线支持范围。清单不代表账号权限。请自行指定兼容接口地址和相应凭据，不要混用网关和原厂的密钥。

在「本地适配」查看来源、版本、权限和合成请求。点「本地编辑」创建独立副本，保存后刷新并确认启用。后续修改参数由新请求读取，改动权限或上游型号映射需要重新确认。可停用或恢复随包版本，原渠道和密钥保留。声明文件只包含受限的数据映射。转换时使用的 New API JavaScript 不在桌面程序中运行。

`apps` 提供两个可选的宿主扩展源码，解压程序不会安装扩展。VS Code 扩展通过应用级设置 `myuri.executable` 指向本机程序，只处理单一选区。应用润色前会复核编辑器、文档实例、版本、选区和原文。Chromium 扩展需要为实际扩展 ID 注册名为 `com.myuri.selection` 的本机消息宿主，仅转交主动点选的文字。可用下方命令生成宿主清单。

## 配置文件

都在 `%APPDATA%\Myuri\`：

| 文件 | 内容 |
| --- | --- |
| `config.toml` | 手势、快捷键、主题、默认模型、语音和 `[preferences]` 偏好 |
| `app-rules.toml` | 可选。每个 `[[app]]` 以 `exe` 指定程序，可用 `deny_read`、`disable_gesture`、`no_copy`、`no_ctrl_c`、`no_uia` 进一步限制 |
| `plugins\local\<id>\manifest.json` | 已保存的本地适配副本 |
| `plugins\versions\<id>\<版本>\manifest.json` | 按版本独立安装的适配 |
| `assistants.toml` | 助手列表，顺序就是面板里的顺序 |
| `prompts\*.md` | 每个助手的系统提示词 |
| `providers.toml` | 对话渠道、模型列表、分组与收藏 |
| `image_providers.toml` | 生图渠道、模型列表、收藏与默认生图参数 |
| `speech_providers.toml` | 语音渠道、识别和合成模型、音色及语音参数 |
| `mcp.toml` | MCP 服务 |
| `skills\*\SKILL.md` | 技能 |
| `history\` | 保存的对话 |

升级时，程序从旧版 `providers.toml` 生成缺失的生图和语音配置，在认证方式兼容时把原渠道凭据复制到对应的凭据条目。目标已经有密钥时使用目标密钥。三个凭据条目的前缀分别是 `Myuri/provider/`、`Myuri/image/` 和 `Myuri/speech/`。

日志在 `%LOCALAPPDATA%\Myuri\logs\myuri.log`，记录内容的类型和长度。

## 命令行

```text
myuri                             启动
myuri --version                   显示当前版本，也可用 -V
myuri settings                    打开设置窗口
myuri autostart [on|off]          查看或开关开机自启
myuri check                       检查配置文件
myuri ask <助手> [文字]           不开窗口直接问，可以接管道
myuri image <渠道> <模型> <描述>  生成图片，可用 --resolution 1K|2K|4K 设分辨率
                                  --ref <图片路径> 添加参考图，可重复传入
myuri models fetch <渠道>         拉取渠道的模型列表并比对
myuri models refresh              更新模型能力目录
myuri key [--image|--speech] <渠道> [--delete]
                                  默认操作对话密钥。从标准输入读入，或用 --delete 删除
myuri mcp <服务> [工具] [JSON]    列出一个 MCP 服务的工具，或直接调用其中一个
myuri browser-manifest <扩展 ID>  输出 Chromium 本机消息宿主清单，不写注册表
myuri quit                        退出
```

## 从源码构建

需要较新的 Rust stable（MSVC 工具链）。

```sh
cargo test --workspace
cargo build --release
```

发布目录包含 `target\release\myuri.exe`、`plugins` 及许可文件。可选扩展放在 `apps`。分发时保留插件子目录结构和原始字节。

也可在 GitHub Actions 手动运行 **Release** 工作流，从该次运行的 Artifacts 下载 `Myuri-windows-x64.zip`。推送匹配 Cargo 版本的 `v*` 标签会走正式发布流程。

代码分两个包：`crates/myuri-core` 是纯逻辑（手势状态机、配置、各家协议的请求和解析），不碰 Win32 也不碰界面，配有合成测试。`crates/myuri` 是程序本体（鼠标钩子、内容抓取、托盘、窗口、网络）。

## 隐私

模型请求发给所选渠道。手动更新模型目录、下载外部图标、同步备份、使用 MCP 服务等操作还会连接各自的目标。密钥由 Windows 凭据管理器保管。自定义请求头、MCP 环境变量和完整对话历史可能包含敏感信息，本机文件需要自行保护。

通用设置中的「仅允许本机连接」立即限制新请求，只接受回环 IP 地址（如 `127.0.0.1` 或 `[::1]`），不经系统代理，不跟随重定向，暂停外部 MCP 程序。该限制独立保存在 `network-policy`，不会通过导入备份改变。本机模型或代理仍可能自行访问外网。

通用模拟复制会短暂使用系统剪贴板。其他应用的延迟复制、剪贴板历史和第三方同步均可能影响结果。敏感应用建议禁用模拟复制或禁止读取。停止等待无法撤回已到达服务端的请求，参考费用以实际服务账单为准。

## 现状

项目还很年轻，每天都在用也每天都在改。对话和生图用得最多；语音、工具调用在 Gemini 和 Anthropic 原生协议下测得相对少。遇到问题欢迎提 [Issue](https://github.com/TheWiseWolfHolo/myuri/issues)。

## 致谢

- [GPUI](https://www.gpui.rs/) 和 [gpui-kit](https://github.com/longbridge/gpui-kit)：界面框架和组件
- [models.dev](https://models.dev)：模型能力数据
- [Lucide](https://lucide.dev)：线条图标
- [Lobe Icons](https://github.com/lobehub/lobe-icons)：模型和厂商图标

## 许可证

[Apache-2.0](LICENSE)
