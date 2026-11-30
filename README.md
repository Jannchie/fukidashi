<p align="center">
  <img src="src-tauri/icons/icon.svg" width="88" alt="" />
  <h1 align="center">Fukidashi</h1>
  <p align="center">
    <a href="https://github.com/Jannchie/fukidashi/releases/latest"><img src="https://img.shields.io/github/v/release/Jannchie/fukidashi" alt="release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/github/license/Jannchie/fukidashi" alt="license" /></a>
  </p>
</p>

Fukidashi 实时提取视觉小说中的日文文本，为汉字标注振假名，并调用本地或云端模型翻译。

文本提取基于 [LunaTranslator](https://github.com/HIllya51/LunaTranslator) 的 LunaHook，Fukidashi 只保留阅读所需的部分：

- 从多个钩子来源中自动判断正文，无需手动挑选
- 过滤打开回看（backlog）或快进时重新绘制的旧文本
- 按游戏保存全部原文与译文，重新连接后可继续向上翻阅
- 针对 Sakura、GalTransl 等翻译模型使用其指定的提示词格式

仅支持 Windows。

## 安装

从 [Releases](https://github.com/Jannchie/fukidashi/releases/latest) 下载 `Fukidashi_*_x64-setup.exe` 并运行。新版本发布后，应用顶栏会显示更新按钮。

游戏以管理员权限运行时，Fukidashi 也需要以管理员权限运行。

## 使用

1. 启动游戏，在 Fukidashi 中点击「连接到游戏」并选择游戏窗口
2. 在游戏中推进对话，正文随之显示
3. 连接过的游戏会被记录，下次启动游戏时自动连接

正文来源识别有误时，可在底部的来源栏中手动指定，该选择按游戏保存。

有些游戏的名字框和台词是两路分开输出的。这时在来源栏里把只出人名的那一路设为「人名」，名字会拼成 `名「台词」` 的形式，入库、翻译时都带着说话人。这个选择也按游戏保存。

## 翻译

翻译设置接受任意 OpenAI 兼容接口，内置 Ollama、LM Studio、llama.cpp 的地址预设。

本地部署推荐 [Sakura-GalTransl-14B](https://huggingface.co/SakuraLLM/Sakura-GalTransl-14B-v3.8)，Q6_K 量化版本约占用 12 GB 显存。导入 Ollama 后，在翻译设置中选择该模型即可。

也支持 [PLaMo 3 Translate](https://huggingface.co/pfnet/plamo-3-translate-8b-GGUF)，可译成简体中文、繁体中文或英文：

```sh
ollama pull hf.co/pfnet/plamo-3-translate-8b-GGUF:Q4_K_M
```

PLaMo 不走 chat 接口：Fukidashi 自己拼它的 PFML3 提示词，发给 `/v1/completions`（llama.cpp、LM Studio）；连的是 Ollama 时改走原生的 `/api/generate`（raw 模式）。PLaMo 会把 `名「台词」` 改写成 `名：“台词”`，Fukidashi 会按原文改回「」。

翻译设置里可以给当前游戏编辑用语集，一行一条 `原词->译词 #备注`，与 GalTransl / LunaTranslator 的写法相同。每句只附带原文里出现的词条，按各模型的格式拼进提示词：Sakura-GalTransl 和 Sakura 用它们的术语表，PLaMo 用 glossary 段（不带备注），其他模型写进系统提示词。

每个游戏还有一份剧情笔记（人物的性别、身份、关系、称呼，剧情概要），会提供给 PLaMo（放进它的 context 段）和通用模型；Sakura 系列的提示词格式是训练时固定的，不附带。笔记可以手写；在翻译设置里选一个通用模型作剧情整理模型（如 `qwen3`）后，每翻 30 句会在后台更新一次笔记，并把新出现的人名补进用语集，已有的词条不会被改动。整理模型太小容易写错人物信息，建议用 14B 以上的模型，或留意笔记内容。

每条译文都记下了出自哪个模型。重新连上游戏时，会取回这个游戏最近几句同一模型的译文作上下文，人名与语气能接上前文。

## 开发

```sh
pnpm install
pnpm lunahook:fetch   # 下载 VERSION 文件中记录版本的 LunaHook
pnpm tauri dev
```

- `pnpm lunahook:update [tag]`：升级 LunaHook 至最新版本或指定版本
- `pnpm release <patch|minor|major|x.y.z> [--push]`：更新版本号并打 tag，推送后由 GitHub Actions 构建并发布

## License

[GPL-3.0-or-later](LICENSE)。随附的 LunaHook 同样以 GPLv3 发布，见 [NOTICE](src-tauri/resources/lunahook/NOTICE.md)。
