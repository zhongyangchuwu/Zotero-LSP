# zotero-lsp

独立的 Rust `stdio` 语言服务器。它读 Zotero 10 的个人文库，在 Markdown、LaTeX 和 Typst 中补全文献、预览条目、解析 Zotero 链接、插入批注并提示找不到的显式引文。无需 Zotero 扩展或 Neovim 插件，不会修改 Zotero 文库。

## 安装并连接 Zotero

在 Zotero **设置 → 高级**中启用**允许此计算机上的其他应用程序与 Zotero 通信**。确认本机能访问 `/api/users/0/items`，然后在本目录安装：

```sh
curl -fsS -o /dev/null 'http://127.0.0.1:23119/api/users/0/items/top?limit=1'
just install
```

未安装 `just` 时，可在本目录直接运行 `cargo install --locked --path .`。

确保 Cargo 的安装目录（通常是 `~/.cargo/bin`）位于 `$PATH`。如果 Neovim 在 WSL 中、Zotero 在 Windows 上且 WSL 无法通过 `127.0.0.1` 连接，先确认 WSL 能访问 Windows 上的端口，再用 `--endpoint` 或 `ZOTERO_LSP_ENDPOINT` 指定可达的 HTTP(S) 源地址。不需要 API key。Windows 和 WSL 直接调用 Windows 协议处理程序打开 `zotero://` 链接，不经过 `cmd.exe`。

## Neovim 0.11+

把以下配置加入 `init.lua`；可与 `marksman`、`texlab` 和 `tinymist` 同时启用：

```lua
vim.lsp.config('zotero_lsp', {
  cmd = { 'zotero-lsp' },
  -- WSL 非镜像网络可在 cmd 后加 '--endpoint', 'http://<Windows 主机地址>:23119'
  filetypes = { 'markdown', 'tex', 'plaintex', 'typst' },
  root_markers = { '.git', '.obsidian', 'main.tex', 'main.typ' },
  workspace_required = false,
})
vim.lsp.enable('zotero_lsp')
```

- 在 `[@`、`@`、`\cite{` 或 `#cite(<` 后输入 citekey、标题、作者、年份或标签。没有补全插件时，用 `<C-x><C-o>` 手动触发。文献键优先取 Zotero 的 `citationKey`，其次取 `Extra` 中的 `Citation Key:`，均不存在时用 Zotero 条目键。
- Markdown 中用 `@citekey#` 搜索该文献的批注，插入带页码回链的引用块。`K` 查看文献卡片；`gra` 在引文处打开 PDF、定位条目，或插入全部批注或单条批注。在 PDF 回链上按 `gra`，会保留链接中的页码和批注位置。
- 找不到的显式引文显示 Hint；裸 `@word` 不报错。仅索引个人文库，群组链接不会参与个人文库诊断。
- 手动刷新当前缓冲区的 Zotero 索引：`:lua vim.lsp.get_clients({bufnr=0,name='zotero_lsp'})[1]:exec_cmd({command='zotero.refresh'}, {bufnr=0})`。

服务器启动时先加载离线快照，再在后台同步。默认每 8 秒或保存文件时检查增量；版本未变时接受 Zotero 的 `304` 响应，不重写快照。定期全量对照仍会检查未纳入增量的本地修改。同步失败时只记录一次错误，自动检查会退避；手动刷新不受退避限制。用 `--refresh-seconds 0` 可关闭定时刷新，保留启动、保存及手动刷新。

快照包含文献元数据及批注文本；Linux 默认保存到 `$XDG_CACHE_HOME/zotero-lsp/index.json`（未设定时在 `~/.cache`），其他平台使用系统缓存目录。可用 `--cache` 或 `ZOTERO_LSP_CACHE` 指定路径。日志写入 `stderr`，不混入 LSP 消息。
