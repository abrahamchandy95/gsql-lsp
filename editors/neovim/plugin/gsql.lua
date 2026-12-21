if vim.g.loaded_gsql then
  return
end
vim.g.loaded_gsql = true

-- The colors of GSQL's own kinds of names. Each is a default link to a group of
-- the color scheme, so a scheme that styles one, or a `:highlight` of your own,
-- takes its place. (Neovim puts default links back after the `:highlight clear`
-- of a color scheme, so they are set once.)
do
  local function link(name, target)
    vim.api.nvim_set_hl(0, name, { link = target, default = true })
  end
  -- Two of the three to restyle (GsqlVertexSet is below): accumulators, and the
  -- names of edge types.
  link('GsqlAccumulator', '@lsp.type.enumMember')
  link('GsqlEdgeType', '@label')
  -- Where tree-sitter tells them apart (queries/gsql/highlights.scm) ...
  link('@variable.member.accumulator.gsql', 'GsqlAccumulator')
  link('@type.edge.gsql', 'GsqlEdgeType')
  -- ... and where the language server does.
  link('@lsp.typemod.variable.static.gsql', 'GsqlAccumulator') -- @@global
  link('@lsp.typemod.property.static.gsql', 'GsqlAccumulator') -- @local, on a vertex
  link('@lsp.type.struct.gsql', 'GsqlEdgeType')
  -- Built-in types (INT, SumAccum) as tree-sitter colors them, apart from the
  -- types of the schema.
  link('@lsp.typemod.type.defaultLibrary.gsql', '@type.builtin')
  -- The vertex sets of a query, which the server marks, are bold in the color
  -- of a variable wherever they stand: after FROM, tree-sitter cannot tell one
  -- from a vertex type, and colors it as a type.
  link('@lsp.typemod.variable.vertexSet.gsql', 'GsqlVertexSet')
end

-- GsqlVertexSet is no link, because a link cannot add the bold: its color is
-- read from the color scheme, and read again when another scheme loads. A
-- GsqlVertexSet of your own, or of the color scheme, is left as it is.
do
  local ours
  local function vertex_set()
    local now = vim.api.nvim_get_hl(0, { name = 'GsqlVertexSet' })
    if next(now) ~= nil and not vim.deep_equal(now, ours) then
      return
    end
    local function color(name)
      return vim.api.nvim_get_hl(0, { name = name, link = false }).fg
    end
    vim.api.nvim_set_hl(0, 'GsqlVertexSet', { fg = color('@variable') or color('Normal'), bold = true })
    ours = vim.api.nvim_get_hl(0, { name = 'GsqlVertexSet' })
  end
  vertex_set()
  vim.api.nvim_create_autocmd('ColorScheme', {
    group = vim.api.nvim_create_augroup('gsql_highlights', { clear = true }),
    callback = vertex_set,
  })
end

vim.api.nvim_create_user_command('GsqlBuildParser', function()
  require('gsql').build_parser()
end, { desc = 'Compile the tree-sitter-gsql parser into this plugin' })

local function install(args)
  require('gsql').install({ version = args.args ~= '' and args.args or nil })
end
vim.api.nvim_create_user_command('GsqlInstall', install, {
  nargs = '?',
  desc = 'Download the gsql-lsp release binary (optionally a tag such as v0.1.0) into stdpath("data")/gsql/bin',
})
vim.api.nvim_create_user_command('GsqlUpdate', install, {
  nargs = '?',
  desc = 'Same as :GsqlInstall: download the latest release again',
})
