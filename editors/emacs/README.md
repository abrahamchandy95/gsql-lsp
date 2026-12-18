# GSQL for Emacs

`gsql-ts-mode.el` is a tree-sitter major mode. It registers `gsql-lsp` with Eglot.

## 1. The server

```sh
sh scripts/install.sh
cargo install --path crates/gsql-lsp
```

or download `gsql-lsp-<target>.tar.gz` from the GitHub releases page and put the
binary on PATH (Emacs reads `exec-path`; GUI Emacs on macOS may need
`exec-path-from-shell`).

## 2. The mode

```elisp
(add-to-list 'load-path "/path/to/gsql-lsp/editors/emacs")
(require 'gsql-ts-mode)
(add-hook 'gsql-ts-mode-hook #'eglot-ensure)
```

## 3. The grammar

Needs a C compiler. `gsql-ts-mode.el` adds this entry to
`treesit-language-source-alist` (the repository URL appears there only; the
generated `src/parser.c` is committed, so the tree-sitter CLI is not needed):

```elisp
(gsql "https://github.com/abrahamchandy95/gsql-lsp" "main" "tree-sitter-gsql/src")
```

Run `M-x treesit-install-language-grammar RET gsql RET` once. From a local
checkout, use a path instead:

```elisp
(setf (alist-get 'gsql treesit-language-source-alist)
      '("/path/to/gsql-lsp" nil "tree-sitter-gsql/src"))
```

Open a `.gsql` file; `M-x eglot` starts the server if `eglot-ensure` is not used.

## Comments and `auto-fill-mode`

With `auto-fill-mode`, typing past `fill-column` breaks only a line that holds
nothing but a comment; the new line starts with the same `//` (or `#`) and
indentation. Code and a comment after code are never broken, since the words
moved to the next line would be read as code.

Status: not run (Emacs is not installed on the development machine).
