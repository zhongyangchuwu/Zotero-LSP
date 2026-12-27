# [Zotero-LSP](https://github.com/zhongyangchuwu/Zotero-LSP) 更新日志

## [1.0.1](https://github.com/zhongyangchuwu/Zotero-LSP/releases/tag/v1.0.1)

首个稳定版，面向 Zotero 11。沿用 `stdio` 和个人库默认配置，不需要 Zotero 插件或 API 密钥。

- Markdown、LaTeX、Typst 可按文稿顺序查看引文大纲、跳到已声明的本地 `.bib` 条目、列出和高亮同一引文的所有位置。缺失引文显示 Warning，可单独关闭。
- 支持按中英文标题、作者、年份、标签组合补全。多引文只替换当前键；优先使用原生 `citationKey`，兼容 `Extra` 的 `Citation Key:`。
- 悬浮卡展示笔记和 PDF 批注数量、来源、标签及最多 6 个 `Extra` 自定义字段。支持通过代码动作定位 Zotero 条目、打开 PDF、插入带页码回链的批注。打开命令成功时返回目标 URI。
- 群组库默认关闭。可显式发现全部群组，或只同步指定 ID。各库独立跟踪版本、附件和批注；某个群组不可用时保留其最近的快照。
- 启动时读取离线快照。后台分页同步、检查删除和库切换，失败时退避；没有可用索引时不发布缺失引文警告。
- 提供 Linux x86_64、macOS arm64/x86_64、Windows x86_64 的自动打包与 SHA-256 清单，以及隔离的 Zotero 11 Linux 实机测试脚本。

## [1.0.0](https://github.com/zhongyangchuwu/Zotero-LSP/tree/v1.0.0)（仅源码标签）

macOS arm64 构建未能分配到运行器，未发布二进制包。1.0.1 更换了该平台的构建镜像，语言服务器功能不变。

## 0.1.0

初版 Rust 语言服务器，支持 Zotero 个人库检索、引文补全、悬浮预览和批注插入。
