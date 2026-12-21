-- Makes the repository root a plugin for lazy.nvim and vim.pack, which install
-- the whole repository: the real plugin is in editors/neovim. This puts it on
-- 'runtimepath' and loads its module under the same name.
local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
local dir = root .. '/editors/neovim'
local rtp = vim.opt.rtp:get()
local function find(test)
  for i, path in ipairs(rtp) do
    if test(vim.fs.normalize(path)) then
      return i
    end
  end
end
if not find(function(path) return path == vim.fs.normalize(dir) end) then
  -- Right after the repository (else in front of the first after/ directory):
  -- the after/ directories come last, so that a user's after/ftplugin/gsql.lua
  -- and after/lsp/gsql_lsp.lua override the files of this plugin.
  local repository = find(function(path) return path == vim.fs.normalize(root) end)
  local after = find(function(path) return path:match('/after$') ~= nil end)
  table.insert(rtp, repository and repository + 1 or after or #rtp + 1, dir)
  vim.opt.rtp = rtp
end
return dofile(dir .. '/lua/gsql/init.lua')
