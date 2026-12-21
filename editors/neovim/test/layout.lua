-- Tests the repository root as a plugin, the way lazy.nvim and vim.pack install
-- it (the whole repository, the plugin directory added to 'runtimepath' and its
-- plugin/ files sourced): the root-level lua/ and plugin/ shims must make
-- `require('gsql')`, filetype detection, ftplugin, queries, the LSP config and
-- the parser build work from editors/neovim.
--
--   nvim --headless --clean -u NONE -l editors/neovim/test/layout.lua
--
-- With LAZY_NVIM=<path to lazy.nvim> it also loads the copy through the real
-- lazy.nvim, in a child Neovim with private XDG directories.

local repo = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h:h')
-- Nothing of this run stays in the cache of the person who runs it: the plugin
-- keeps the colors of opened files there (lua/gsql/colors.lua).
vim.env.XDG_CACHE_HOME = vim.fn.tempname()

local failures = 0
local function check(condition, message)
  if condition then
    print('ok   ' .. message)
  else
    failures = failures + 1
    print('FAIL ' .. message)
  end
end

local function finish()
  print(failures == 0 and 'all checks passed' or (failures .. ' check(s) failed'))
  vim.cmd(failures == 0 and 'qall!' or 'cquit!')
end

local function sh(cmd, opts)
  local result = vim.system({ 'sh', '-c', cmd }, vim.tbl_extend('force', { text = true }, opts or {})):wait()
  return result
end

-- A copy of the repository without build output, like a fresh clone.
local tmp = vim.fn.tempname()
local root = tmp .. '/gsql-lsp'
vim.fn.mkdir(root, 'p')
local copied = sh(('cd %s && cp -R lua plugin editors tree-sitter-gsql %s/ && rm -rf %s/editors/neovim/parser'):format(
  vim.fn.shellescape(repo), vim.fn.shellescape(root), vim.fn.shellescape(root)))
check(copied.code == 0, 'copied the repository layout: ' .. (copied.stderr or ''))

local plugin = root .. '/editors/neovim'
local function count(list, value)
  local n = 0
  for _, item in ipairs(list) do
    if vim.fs.normalize(item) == vim.fs.normalize(value) then
      n = n + 1
    end
  end
  return n
end

-- A user's own after/ directory: the last entry of 'runtimepath', as in every configuration.
local user_after = tmp .. '/user/after'
vim.fn.mkdir(user_after .. '/ftplugin', 'p')
vim.fn.mkdir(user_after .. '/lsp', 'p')
vim.fn.writefile({ 'vim.bo.shiftwidth = 2' }, user_after .. '/ftplugin/gsql.lua')
vim.fn.writefile({ "return { settings = { gsql = { format = { keywordCase = 'upper' } } } }" }, user_after .. '/lsp/gsql_lsp.lua')
vim.opt.rtp:append(user_after)
local function position(list, value)
  for i, item in ipairs(list) do
    if vim.fs.normalize(item) == vim.fs.normalize(value) then
      return i
    end
  end
end

-- What the package manager does: the clone's root on 'runtimepath', then its plugin/ files.
vim.opt.rtp:prepend(root)
check(vim.fn.exists(':GsqlInstall') == 0, 'no commands before the plugin is sourced')
vim.cmd('source ' .. root .. '/plugin/gsql.lua')

local gsql = require('gsql')
check(gsql.plugin_dir == plugin, 'require("gsql") is the module in editors/neovim: ' .. gsql.plugin_dir)
check(gsql.grammar_dir == root .. '/tree-sitter-gsql', 'the grammar is found relative to the repository root')
check(count(vim.opt.rtp:get(), plugin) == 1, 'editors/neovim is on runtimepath exactly once')
check(position(vim.opt.rtp:get(), plugin) == position(vim.opt.rtp:get(), root) + 1, '... right after the repository')
check(position(vim.opt.rtp:get(), plugin) < position(vim.opt.rtp:get(), user_after), '... and before the after/ directories')
vim.cmd('source ' .. root .. '/plugin/gsql.lua')
package.loaded.gsql = nil
require('gsql')
check(count(vim.opt.rtp:get(), plugin) == 1, '... also after sourcing and requiring again')
check(vim.fn.exists(':GsqlInstall') == 2 and vim.fn.exists(':GsqlUpdate') == 2 and vim.fn.exists(':GsqlBuildParser') == 2, 'the user commands exist')
check(vim.filetype.match({ filename = 'a.gsql' }) == 'gsql', 'ftdetect: *.gsql is detected')
check(type(require('gsql.health').check) == 'function', 'require("gsql.health") resolves')
check(#vim.treesitter.query.get_files('gsql', 'highlights') > 0, 'queries/gsql/highlights.scm is found')
check(count(vim.api.nvim_get_runtime_file('lsp/gsql_lsp.lua', true), plugin .. '/lsp/gsql_lsp.lua') == 1, 'lsp/gsql_lsp.lua is found')

-- Without a parser and without a C compiler, the first GSQL buffer says why it has no colors.
local function parser_loads()
  -- (Neovim 0.11 and later return nil for a missing parser; they do not raise an error.)
  local ok, loaded = pcall(vim.treesitter.language.add, 'gsql')
  return ok and loaded == true
end
check(not parser_loads(), 'the fresh copy has no parser')
local notes, notify, compiler = {}, vim.notify, gsql.compiler
vim.notify = function(message, level)
  table.insert(notes, { message = message, level = level })
end
gsql.compiler = function() end
gsql.setup({ lsp = false, install = false })
vim.cmd('filetype plugin on')
vim.fn.writefile({ 'LS' }, tmp .. '/first.gsql')
vim.cmd('edit ' .. tmp .. '/first.gsql')
vim.wait(500, function()
  return #notes > 0
end)
check(
  #notes == 1 and notes[1].level == vim.log.levels.WARN and notes[1].message:find('no C compiler', 1, true) ~= nil,
  'a missing parser with no C compiler is reported once: ' .. vim.inspect(notes):gsub('%s+', ' ')
)
gsql.compiler = compiler
vim.cmd('bwipeout!')

-- A build that fails is reported once. It is not tried again at every start: only
-- when the grammar has changed, or with :GsqlBuildParser.
local failing_cc, cc_log, real_cc = tmp .. '/failing-cc', tmp .. '/cc.log', vim.env.CC
vim.fn.writefile({ '#!/bin/sh', 'echo run >> ' .. vim.fn.shellescape(cc_log), 'echo "cannot compile" >&2', 'exit 1' }, failing_cc)
vim.uv.fs_chmod(failing_cc, tonumber('755', 8))
vim.env.CC = failing_cc
local function attempts()
  return vim.uv.fs_stat(cc_log) and #vim.fn.readfile(cc_log) or 0
end
local function wait_for(start)
  local result
  start(function(ok)
    result = ok
  end)
  vim.wait(20000, function()
    return result ~= nil
  end)
  return result
end
local function errors()
  return vim.tbl_filter(function(note)
    return note.level == vim.log.levels.ERROR
  end, notes)
end
notes = {}
check(wait_for(gsql.ensure_parser) == false and attempts() == 1, 'a build that fails is tried once')
check(#errors() == 1 and errors()[1].message:find('cannot compile', 1, true) ~= nil, '... and reported with what the compiler said')
check(wait_for(gsql.ensure_parser) == false and attempts() == 1 and #errors() == 1, '... and not tried again at the next start')
check(#vim.api.nvim_get_runtime_file('parser/gsql.*', true) == 0, '... and what it leaves behind is not taken for a parser')
notes = {}
gsql.setup({ lsp = false, install = false })
vim.cmd('edit ' .. tmp .. '/first.gsql')
vim.wait(500, function()
  return #notes > 0
end)
check(
  attempts() == 1 and #notes == 1 and notes[1].level == vim.log.levels.WARN and notes[1].message:find(':GsqlBuildParser', 1, true) ~= nil,
  '... but the first GSQL buffer says how to try again: ' .. vim.inspect(notes):gsub('%s+', ' ')
)
vim.cmd('bwipeout!')
local parser_c = root .. '/tree-sitter-gsql/src/parser.c'
local written = vim.uv.fs_stat(parser_c)
vim.uv.fs_utime(parser_c, written.atime.sec, written.mtime.sec + 10)
check(wait_for(gsql.ensure_parser) == false and attempts() == 2, '... until the grammar changes')
vim.uv.fs_utime(parser_c, written.atime.sec, written.mtime.sec)
check(wait_for(gsql.build_parser) == false and attempts() == 3, ':GsqlBuildParser always tries')
vim.env.CC = real_cc
vim.notify = notify

-- The parser is built from tree-sitter-gsql/src/parser.c of the copy.
local built
gsql.build_parser(function(ok)
  built = ok
end)
vim.wait(60000, function()
  return built ~= nil
end)
check(built and vim.uv.fs_stat(plugin .. '/parser/gsql.so') ~= nil, 'the parser builds into editors/neovim/parser')
check(wait_for(gsql.ensure_parser) == true and attempts() == 3, '... and a build that worked is not repeated')
check(parser_loads(), 'the parser loads')

-- ftplugin and highlighting through the runtimepath entry.
vim.cmd('filetype plugin on')
vim.fn.writefile({ 'CREATE QUERY q() FOR GRAPH g {', '  PRINT 1;', '}' }, tmp .. '/q.gsql')
vim.cmd('edit ' .. tmp .. '/q.gsql')
check(vim.bo.filetype == 'gsql', 'filetype gsql')
check(vim.bo.commentstring == '// %s', 'ftplugin ran')
check(vim.bo.shiftwidth == 2, "the user's after/ftplugin/gsql.lua overrides the plugin's: shiftwidth=" .. vim.bo.shiftwidth)
check(vim.treesitter.highlighter.active[vim.api.nvim_get_current_buf()] ~= nil, 'tree-sitter highlighting started')

gsql.setup({ cmd = { 'gsql-lsp' } })
check(vim.lsp.is_enabled('gsql_lsp'), 'setup() enables gsql_lsp')
check(vim.lsp.config.gsql_lsp.filetypes[1] == 'gsql', 'the lsp config of editors/neovim is used')
local settings = vim.lsp.config.gsql_lsp.settings.gsql
check(settings.format.keywordCase == 'upper', "the user's after/lsp/gsql_lsp.lua overrides the plugin's: keywordCase=" .. tostring(settings.format.keywordCase))
check(settings.inlayHints.enabled == true, '... and the other settings of the plugin stay')

-- The real lazy.nvim, when given.
local lazy = vim.env.LAZY_NVIM
if lazy and lazy ~= '' then
  local home = tmp .. '/lazyhome'
  vim.fn.mkdir(home, 'p')
  local init = tmp .. '/lazy-init.lua'
  vim.fn.writefile({
    'vim.opt.rtp:prepend(' .. vim.inspect(lazy) .. ')',
    "require('lazy').setup({",
    '  { dir = ' .. vim.inspect(root) .. ', name = "gsql-lsp", opts = { cmd = { "gsql-lsp" } } },',
    '}, { install = { missing = false }, checker = { enabled = false }, change_detection = { enabled = false },',
    '     performance = { rtp = { reset = true } }, lockfile = ' .. vim.inspect(tmp .. '/lazy-lock.json') .. ' })',
    'local out = {}',
    "local function add(s) table.insert(out, s) end",
    "add('module ' .. tostring(require('gsql').plugin_dir))",
    "add('command ' .. vim.fn.exists(':GsqlInstall'))",
    "add('ft ' .. tostring(vim.filetype.match({ filename = 'a.gsql' })))",
    "add('queries ' .. #vim.treesitter.query.get_files('gsql', 'highlights'))",
    "add('lsp ' .. tostring(vim.lsp.is_enabled('gsql_lsp')))",
    "io.stdout:write(table.concat(out, '\\n') .. '\\n')",
  }, init)
  local result = vim.system({ 'nvim', '--headless', '-u', init, '+qall!' }, {
    text = true,
    env = {
      XDG_CONFIG_HOME = home .. '/config',
      XDG_DATA_HOME = home .. '/data',
      XDG_STATE_HOME = home .. '/state',
      XDG_CACHE_HOME = home .. '/cache',
    },
  }):wait()
  local output = (result.stdout or '') .. (result.stderr or '')
  check(output:find('module ' .. plugin, 1, true) ~= nil, 'lazy.nvim: require("gsql") from a plain spec' .. (output:find('module', 1, true) and '' or ': ' .. output))
  check(output:find('command 2', 1, true) ~= nil, 'lazy.nvim: :GsqlInstall exists')
  check(output:find('ft gsql', 1, true) ~= nil, 'lazy.nvim: *.gsql is detected')
  check(output:find('queries 1', 1, true) ~= nil, 'lazy.nvim: queries are found')
  check(output:find('lsp true', 1, true) ~= nil, 'lazy.nvim: opts = {} calls setup() (main module detected)')
else
  print('skip lazy.nvim (set LAZY_NVIM=<path to lazy.nvim> to include it)')
end

vim.fn.delete(tmp, 'rf')
finish()
