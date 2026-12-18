if vim.b.did_ftplugin then
  return
end
vim.b.did_ftplugin = true

vim.bo.commentstring = "// %s"
vim.bo.comments = "s1:/*,mb:*,ex:*/,://,:#"

-- With a 'textwidth', typing past it breaks only a line that holds nothing but a
-- comment, and the new line starts with the same comment marker and indent. Code is
-- not broken, nor a comment after code: the words moved to the next line would be
-- read as code.
vim.opt_local.formatoptions:remove("t")
vim.opt_local.formatoptions:append("cq")

-- The GSQL Style Guide: indent the body of a block by 4 spaces, with spaces instead of
-- tabs. The formatter indents by 'shiftwidth', so typing and formatting agree. A
-- .editorconfig in the project, or your own after/ftplugin/gsql.lua, takes precedence.
local editorconfig = vim.b.editorconfig or {}
if editorconfig.indent_size == nil and editorconfig.indent_style == nil then
  vim.bo.shiftwidth = 4
  vim.bo.softtabstop = 4
  vim.bo.expandtab = true
end

-- Tree-sitter highlighting, when a gsql parser is installed (see :GsqlBuildParser).
pcall(vim.treesitter.start, 0, "gsql")

vim.b.undo_ftplugin =
  "setlocal commentstring< comments< formatoptions< shiftwidth< softtabstop< expandtab<"
