# GSQL for Neovim

TigerGraph GSQL plugin for Neovim 0.11+ (0.12 tested). Provides filetype detection, Tree-sitter queries (highlights, folds, indents, text objects), and language server integration via [gsql-lsp](https://github.com/abrahamchandy95/gsql-lsp).

## Requirements

| Component          | Source                                      | Prerequisite                      |
| ------------------ | ------------------------------------------- | --------------------------------- |
| Plugin             | Plugin manager                              | `git`                             |
| Language Server    | `:GsqlInstall`, `cargo install`, or `$PATH` | `curl` (or `wget`), `tar`         |
| Tree-sitter Parser | Built automatically on `setup()`            | C compiler (`cc`, `gcc`, `clang`) |

Run `:checkhealth gsql` to verify requirements and server paths.

## Installation

### lazy.nvim / LazyVim

Do not lazy-load with `ft = 'gsql'`; filetype detection must run at startup.

```lua
{
  'abrahamchandy95/gsql-lsp',
  build = function() require('gsql').install_sync() end, -- auto-download on install/update
  opts = {},
}
```

## Configuration Options

```lua
opts = {
  cmd = { '/path/to/gsql-lsp' },  -- Custom binary path (skips PATH search)
  version = 'latest',             -- Target release tag for :GsqlInstall
  install = nil,                  -- Missing server: nil (hint), 'auto', 'prompt', or false
  parser = true,                  -- Automatically compile tree-sitter parser
  remember_colors = true,         -- Paint a file in the server's colors from the first frame (see below)
  lsp = {                         -- Extend vim.lsp.config / pass server settings
    settings = {
      gsql = {
        diagnostics = { style = true },
        format = { keywordCase = 'upper' }, -- 'preserve', 'upper', or 'lower'
      },
    },
  },
}
```

## Colors

Tree-sitter colors a file at once, and the language server then colors names by what they are. Both use the groups of your color scheme. Three kinds of names that are GSQL's own have a group each:

| Kind of name                            | Group             | Default                              |
| --------------------------------------- | ----------------- | ------------------------------------ |
| Accumulators (`@@total`, `@score`)      | `GsqlAccumulator` | link to `@lsp.type.enumMember`       |
| Edge types (`Friendship`)               | `GsqlEdgeType`    | link to `@label`                     |
| Vertex sets (`Friends = SELECT ...`)    | `GsqlVertexSet`   | bold, in the color of `@variable`    |

Give any of them a look of your own:

```lua
vim.api.nvim_set_hl(0, 'GsqlAccumulator', { link = 'Special' })
vim.api.nvim_set_hl(0, 'GsqlEdgeType', { fg = '#74c7ec' })
vim.api.nvim_set_hl(0, 'GsqlVertexSet', { link = '@variable' }) -- not bold
```

- **Vertex sets** are marked by the server (a gsql-lsp newer than 1.0.6), also after `FROM`, where Tree-sitter cannot tell one from a vertex type. With an older server they look like any variable.
- **Built-in types** (`INT`, `SumAccum`) take the color of `@type.builtin`, apart from the vertex and tuple types of your schema.

All of these are defaults on groups that end in `.gsql`, set in `plugin/gsql.lua`: a color scheme that styles one, or a `:highlight` of your own, takes its place.

## Colors From the First Frame

The language server colors names by what they are (a parameter, a vertex type, an accumulator), but its answer arrives after Neovim has drawn the file. Without help, a file shows in the colors of Tree-sitter first and changes a moment later.

The plugin remembers the colors the server gave a file, and paints them the next time the same text is opened, until the server answers. If nothing changed, nothing changes on screen.

- **What it covers**: a file you have opened before with the server running, whose text is the same as then.
- **What it does not**: a file opened for the first time, or changed outside Neovim. Those are drawn as before.
- **What is kept**: a hash of the text and the place and kind of each colored word, in `stdpath('cache')/gsql/colors` (at most 300 files). No text of your files is kept, and the folder can be deleted at any time.
- **Turn it off** with `remember_colors = false`.

## Formatting & Style

- **Indentation**: Defaults to 4 spaces (`shiftwidth=4`, `softtabstop=4`, `expandtab`) per the GSQL Style Guide. Respects `.editorconfig`.
- **Comment wrapping**: With a `'textwidth'`, typing past it breaks only a line that holds nothing but a comment; the new line starts with the same `//` (or `#`) and indent. Code and a comment after code are never broken, since the moved words would be read as code (`formatoptions-=t`, `+=cq`, over LazyVim's or your own value).
- **Diagnostics**: Flags lowercase keywords and `#` comments (the style guide prefers `//`). Apply quick fixes with `source.fixAll`.

## Commands

- `:GsqlInstall [tag]` (alias `:GsqlUpdate`): Asynchronously fetches the platform binary, verifies SHA-256 checksums, and installs to `stdpath('data')/gsql/bin/`.
- `:GsqlBuildParser`: Manually compiles `tree-sitter-gsql/src/parser.c` (or use `:TSInstall gsql` if using nvim-treesitter).
- `:checkhealth gsql`: Diagnoses missing tools, server binaries, and parser status.

## Alternative Setups

### vim.pack (Neovim 0.12)

```lua
vim.api.nvim_create_autocmd('PackChanged', {
  callback = function(ev)
    if ev.data.spec.name == 'gsql-lsp' and (ev.data.kind == 'install' or ev.data.kind == 'update') then
      if not ev.data.active then vim.cmd.packadd('gsql-lsp') end
      require('gsql').install_sync()
    end
  end,
})

vim.pack.add({ { src = 'https://github.com/abrahamchandy95/gsql-lsp', name = 'gsql-lsp' } })
require('gsql').setup()
```

### Standalone (Without Plugin)

```lua
vim.filetype.add({ extension = { gsql = 'gsql', gsq = 'gsql' } })
vim.lsp.config('gsql_lsp', {
  cmd = { 'gsql-lsp' },
  filetypes = { 'gsql' },
  root_markers = { { '.gsqlroot' }, { '.git' }, { 'README.md' } },
})
vim.lsp.enable('gsql_lsp')
```

Without the plugin its ftplugin does not run either. For its comment settings, under which typing past `'textwidth'` breaks only comment lines:

```lua
vim.api.nvim_create_autocmd('FileType', {
  pattern = 'gsql',
  callback = function()
    vim.bo.commentstring = "// %s"
    vim.bo.comments = "s1:/*,mb:*,ex:*/,://,:#"
    vim.opt_local.formatoptions:remove("t")
    vim.opt_local.formatoptions:append("cq")
  end,
})
```

## Server Resolution Order

The plugin starts the first available binary found in:

1. `opts.cmd`
2. `$PATH`
3. `:GsqlInstall` binary (`stdpath('data')/gsql/bin/gsql-lsp`)
4. Standard paths (`~/.local/bin`, `$CARGO_HOME/bin`, `/opt/homebrew/bin`, `/usr/local/bin`)

## Testing

```bash
make neovim-test
LAZY_NVIM=~/.local/share/nvim/lazy/lazy.nvim make neovim-test
```
