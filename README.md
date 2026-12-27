# Zotero-LSP

通过 Zotero 11 原生本地 HTTP API，在 Markdown、LaTeX 和 Typst 中补全引文、预览文献、查看引文大纲和打开 PDF。语言服务器用 Rust 编写，通过 `stdio` 通信。它只发送 GET 请求，不需要 API 密钥或 Zotero 插件，不读取 Zotero Profile。

## 安装并连接

从 [Zotero-LSP 最新稳定版](https://github.com/zhongyangchuwu/Zotero-LSP/releases/latest) 下载对应平台的压缩包，用同一版本的 [SHA256SUMS.txt](https://github.com/zhongyangchuwu/Zotero-LSP/releases/latest/download/SHA256SUMS.txt) 核对 SHA-256。解压后把 `zotero-lsp`（Windows 为 `zotero-lsp.exe`）放入 `PATH`。

| 平台 | v1.0.0 下载 |
| --- | --- |
| Linux x86_64 | [zotero-lsp-v1.0.0-x86_64-unknown-linux-gnu.tar.gz](https://github.com/zhongyangchuwu/Zotero-LSP/releases/download/v1.0.0/zotero-lsp-v1.0.0-x86_64-unknown-linux-gnu.tar.gz) |
| macOS Apple 芯片 | [zotero-lsp-v1.0.0-aarch64-apple-darwin.tar.gz](https://github.com/zhongyangchuwu/Zotero-LSP/releases/download/v1.0.0/zotero-lsp-v1.0.0-aarch64-apple-darwin.tar.gz) |
| macOS Intel | [zotero-lsp-v1.0.0-x86_64-apple-darwin.tar.gz](https://github.com/zhongyangchuwu/Zotero-LSP/releases/download/v1.0.0/zotero-lsp-v1.0.0-x86_64-apple-darwin.tar.gz) |
| Windows x86_64 | [zotero-lsp-v1.0.0-x86_64-pc-windows-msvc.zip](https://github.com/zhongyangchuwu/Zotero-LSP/releases/download/v1.0.0/zotero-lsp-v1.0.0-x86_64-pc-windows-msvc.zip) |

上表对应 [v1.0.0 校验清单](https://github.com/zhongyangchuwu/Zotero-LSP/releases/download/v1.0.0/SHA256SUMS.txt)。也可以在 [Zotero-LSP 源码仓库](https://github.com/zhongyangchuwu/Zotero-LSP)根目录运行 `just install`，或直接执行：

```sh
cargo install --locked --path .
zotero-lsp --version
zotero-lsp --help
```

在 Zotero **设置 → 高级**中启用“允许此计算机上的其他应用程序与 Zotero 通信”。在运行编辑器的环境中确认端点可达：

```sh
curl -fsS -o /dev/null 'http://127.0.0.1:23119/api/users/0/items/top?limit=1'
```

如果 Neovim 在 WSL 中而 Zotero 在 Windows 上，优先使用镜像网络和回环地址。若需指定其他地址，仅使用受信任且可达的 HTTP(S) 源，不要把本地 API 暴露到公网。Windows 和 WSL 通过 Windows 协议处理程序打开 `zotero://`，macOS 使用 `open`，其他 Linux 使用 `xdg-open`。

## Neovim 0.11+

原生 LSP 和新版 `nvim-lspconfig` 共用以下配置。先保存为 `~/.config/nvim/lua/zotero_writing.lua`，再选一种方式启用。可以和 `marksman`、`texlab`、`tinymist` 同时使用。

```lua
local function open(command)
  return function()
    vim.lsp.buf.code_action({
      apply = true,
      context = { only = { 'zotero.open' } },
      filter = function(action)
        local cmd = action.command
        return (type(cmd) == 'table' and cmd.command or cmd) == command
      end,
    })
  end
end

return {
  cmd = { 'zotero-lsp' },
  filetypes = { 'markdown', 'quarto', 'rmd', 'tex', 'plaintex', 'latex', 'typst' },
  root_markers = { '.git', '.obsidian', 'main.tex', 'main.typ' },
  workspace_required = false,
  init_options = {
    diagnostics = true,
    include_groups = false, -- true：发现全部群组；只选部分时再设置下面的 ID
    -- group_ids = { 42, 77 },
  },
  on_attach = function(client, buf)
    local function map(lhs, rhs, desc)
      vim.keymap.set('n', lhs, rhs, { buffer = buf, desc = desc })
    end
    map('gd', vim.lsp.buf.definition, '跳到本地 .bib 引文键')
    map('K', vim.lsp.buf.hover, '文献、Bases Extra、笔记和批注')
    map('grr', vim.lsp.buf.references, '列出当前文稿内的引用')
    map('<leader>zs', vim.lsp.buf.document_symbol, '文稿引文大纲')
    map('<leader>zi', open('zotero.openItem'), '在 Zotero 中定位')
    map('<leader>zp', open('zotero.openPdf'), '打开 PDF 或链接中的批注页')
    map('<leader>zr', function()
      client:exec_cmd({ command = 'zotero.refresh', title = '刷新 Zotero' }, { bufnr = buf })
    end, '立即全量刷新')
  end,
}
```

**方式一：原生 `vim.lsp.config`。** 在 `init.lua` 中加入：

```lua
vim.lsp.config('zotero_lsp', require('zotero_writing'))
vim.lsp.enable('zotero_lsp')
```

**方式二：`nvim-lspconfig` 的 `lsp/` 配置目录。** 新建 `~/.config/nvim/lsp/zotero_lsp.lua`：

```lua
return require('zotero_writing')
```

在 `init.lua` 加载插件后启用，无需旧版 `require('lspconfig').setup()` 接口：

```lua
vim.lsp.enable('zotero_lsp')
```

打开文稿后用 `:checkhealth vim.lsp` 检查客户端是否已附加。没有补全插件时可用 `<C-x><C-o>` 手动触发。

## 写作与跳转

- 在 `[@`、`@`、`\cite{` 或 `#cite(<` 后输入中英文标题、作者、年份、标签或引文键。可组合关键词，在 `\cite{a, b}`、`[@a; @b]` 中只替换当前键。依次使用 Zotero 的 `citationKey`、`Extra` 中的 `Citation Key:`、条目键。
- `K` 展示来源、标签、笔记和批注数量以及最多 6 个 `Extra` 自定义字段。Zotero-Bases 的 `阅读阶段: 精读`、`评分：4/5`、`短评: 方法: 可复现` 会直接显示。无需开关，不会改写 `Extra`，也不会把 DOI、arXiv、CSL 变量或 Better BibTeX 指令当成阅读属性。
- `<leader>zs` 依次列出每次引文出现的位置，未命中索引的键标为 `[unresolved]`。也可用 Telescope 的 `lsp_document_symbols` 或支持 LSP `Key` 类型的 Outline、Aerial。`grr` 列出当前文稿中完全相同的引文键，`vim.lsp.buf.document_highlight()` 可高亮它们。
- `gd` 只跳到文稿明确声明的本地 `.bib`，按声明顺序定位第一个匹配条目的键。相对路径以文稿所在目录为准。即使没有 Zotero 索引也可跳转；找不到文件或键时返回空，不会把 `zotero://` 当成文件地址。支持下列声明，路径须为字面量：

| 文稿 | 示例 |
| --- | --- |
| LaTeX | `\bibliography{refs,more}` 或 `\addbibresource{bib/refs.bib}` |
| Typst | `#bibliography("refs.bib")` 或 `#bibliography(("a.bib", "b.bib"))` |
| Markdown | 文首 `---` 与 `---` 之间的 `bibliography: refs.bib`，也可用 `bibliography: [a.bib, b.bib]` 或分行列表 |

- `gra` 列出可用动作：定位条目、打开 PDF、插入单条或全部批注。Markdown 中还可用 `@citekey#` 搜索批注并插入引用块。页码链接使用 PDF 的实际页序，印刷页码仅用于显示。
- 支持 `CodeAction` 字面量的客户端可用 `context.only` 筛选 `zotero.open` 或 `zotero.insertAnnotation`。仅支持 `Command` 的客户端会收到直接打开的命令，不提供批注编辑。
- `DocumentLink` 保留已有的个人库和群组库 URI，含页码和批注。`workspace/executeCommand` 的 `zotero.openItem`、`zotero.openPdf` 接受一个引文键、条目键或与动作匹配的完整 Zotero URI，调用系统打开程序，成功后返回该 URI。`zotero.refresh` 不带参数。
- 未解析的引文显示 Warning。代码、邮箱、本文已定义的 Typst 标签和 `\nocite{*}` 不参与诊断。没有可用索引时不报缺失；未同步群组的显式链接不会误指向个人库。

## 启动参数与初始化选项

直接启动 `zotero-lsp` 会等待 LSP 输入。`--help`、`--version` 输出到标准输出后退出；服务运行时日志写入标准错误。

| CLI | 默认值与用途 |
| --- | --- |
| `--endpoint URL` | `http://127.0.0.1:23119`；也可设 `ZOTERO_LSP_ENDPOINT`。只填源地址，不加 `/api`、凭据、查询或片段。 |
| `--cache PATH` | `ZOTERO_LSP_CACHE` 或系统缓存目录下的 `zotero-lsp/index.json`。不同端点建议使用不同文件。 |
| `--refresh-seconds N` | 默认 `8`；`0` 关闭定时刷新，仍会在启动、保存或手动刷新时同步。 |
| `--include-groups` | 默认关闭。开启后通过 `/api/users/0/groups` 发现群组。 |
| `--group-ids 42,77` | 只同步指定的群组，自动开启群组模式，跳过发现。可重复传入，ID 必须是正整数。个人库始终保留。 |

`initializationOptions`（Neovim 的 `init_options`）支持下列字段，也可放在 `zotero` 对象下。端点、缓存路径和轮询周期只在启动时通过 CLI 配置。

| 字段 | 作用 |
| --- | --- |
| `diagnostics` | 默认 `true`。运行中可通过 `workspace/didChangeConfiguration` 发送 `settings = { zotero = { diagnostics = false } }` 清空诊断，改回 `true` 重新检查。 |
| `include_groups` / `includeGroups` | 省略时沿用 CLI；显式 `false` 优先于 ID 列表和 CLI，连离线群组缓存也不加载到索引。 |
| `group_ids` / `groupIds` | 正整数数组，覆盖 CLI 列表。单独指定非空数组即开启；开启时空数组表示发现全部群组。修改群组配置后重启 LSP。 |

默认只请求 `/api/users/0/items`。启用后，各群组从 `/api/groups/<id>/items` 分页同步，独立跟踪版本、删除项和快照。一个群组失败时保留该库上次的可用数据；成功发现已退出的群组后移除对应缓存。条目、附件和批注只在本库内关联。遇到同名裸键时，优先个人库，其次按群组 ID 由小到大；要指定库请使用完整 URI，或设置不同的引文键。

启动时先读取快照，再后台同步。版本未变时接受 `304`，不重写快照。每 60 秒到期后的下一次检查全量对照。连接超时 2 秒，单个请求含响应体限时 5 秒。个人库同步失败后按 16、32、60 秒退避，手动刷新可立即重试或取消。快照含元数据、`Extra` 和批注文本，不含笔记正文。Linux 默认路径是 `$XDG_CACHE_HOME/zotero-lsp/index.json`，未设置时使用 `~/.cache/zotero-lsp/index.json`。

## 验证与发版

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
python3 scripts/smoke-zotero11.py --zotero /opt/Zotero_linux-x86_64/zotero
```

最后一步需要官方 Linux 版 Zotero 11、Python 3、`Xvfb`、`xvfb-run`、`xauth`、`xdotool` 和 `dbus-run-session`。脚本在 `target/` 下创建临时 HOME、Profile 和数据目录，分配独立回环端口，不使用 23119。只有测试脚本会在独立 Xvfb 中确认单次写入授权，向空库写入测试文献、生成的 PDF、笔记和批注。它检查真实 HTTP 增量请求、stdio 协议和断连重启，退出后清理测试数据。

[CI](https://github.com/zhongyangchuwu/Zotero-LSP/actions/workflows/ci.yml) 在 PR 和推送 `main` 时检查格式、Clippy 和测试。首次发布前，在 GitHub 启用匹配 `v*` 的标签规则集，仅允许发布者创建标签，禁止更新和删除。推送新的受保护附注标签 `vX.Y.Z` 后，[Release](https://github.com/zhongyangchuwu/Zotero-LSP/actions/workflows/release.yml) 会核对两个 Cargo 文件中的版本，确认提交已在 `main` 历史内，重新运行 CI，在四个平台分别解压并验证可执行文件，再发布归档和 `SHA256SUMS.txt`。详见[更新日志](CHANGELOG.md)。
