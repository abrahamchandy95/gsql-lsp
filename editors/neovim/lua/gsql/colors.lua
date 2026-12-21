-- Colors from the first frame.
--
-- The language server colors names by what they are (a parameter, a vertex
-- type, an accumulator), but its answer comes after Neovim has drawn the file:
-- the text shows in the colors of tree-sitter first and changes a moment later.
-- This module remembers the colors that the server gave a file, and paints
-- them the next time the same text is opened, until the server answers. A file
-- that is opened for the first time, or was changed outside Neovim, has no
-- remembered colors and is drawn as before.
--
-- Kept per file, under stdpath("cache")/gsql/colors: a hash of its text and
-- the place and kind of every colored word. No text of the file is kept.
local M = {}

local api, uv = vim.api, vim.uv
local bit = require("bit")

--- Where the remembered colors are kept.
M.dir = vim.fn.stdpath("cache") .. "/gsql/colors"
--- How many files are remembered; the ones saved longest ago are dropped.
M.max_files = 300
--- A text of more bytes than this is not remembered.
M.max_bytes = 512 * 1024
--- Remembered colors are taken off again when the server has not answered
--- after this many milliseconds (it is not installed, or sends no colors).
M.give_up_ms = 10000

local FORMAT = 1
local METHOD = "textDocument/semanticTokens/full"
local SERVER = "gsql_lsp"
local ns = api.nvim_create_namespace("gsql.remembered_colors")

---@class gsql.colors.Entry  What is kept of a file.
---@field v integer           format of the entry
---@field hash string         sha256 of the text
---@field types string[]      the token types of the server
---@field modifiers string[]  the token modifiers of the server
---@field tokens integer[]    line, start, end, type, modifiers of every token (0-based, byte columns, end exclusive)

---@class gsql.colors.State  What is known of a buffer.
---@field tick integer               changedtick of the text that was looked at
---@field entry? gsql.colors.Entry   the colors of that text, as they are on disk
---@field lines? table<integer, table[]>  what is painted, by line; nil when nothing is

--- By buffer; false for a buffer that is not a GSQL file.
---@type table<integer, gsql.colors.State|false>
local buffers = {}
M._buffers = buffers

--- Requests for colors that this module sent, as "client:request".
---@type table<string, true>
local ours = {}

--- Whether the buffer is a GSQL file. At the first draw of a file given on the
--- command line the file type may not be set yet, so the name counts too.
---@param buf integer
local function is_gsql(buf)
  local name = api.nvim_buf_get_name(buf)
  if name == "" or vim.bo[buf].buftype ~= "" then
    return false
  end
  return vim.bo[buf].filetype == "gsql" or name:match("%.gsql?$") ~= nil
end

--- The file that holds the remembered colors of the buffer's file.
---@param buf integer
---@return string
local function file_of(buf)
  local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
  return M.dir .. "/" .. vim.fn.sha256(name) .. ".mpack"
end

--- The hash of the buffer's text; nil for a text that is too large to remember.
---@param buf integer
---@return string?
local function text_hash(buf)
  local bytes = api.nvim_buf_get_offset(buf, api.nvim_buf_line_count(buf))
  if bytes < 0 or bytes > M.max_bytes then
    return nil
  end
  local lines = api.nvim_buf_get_lines(buf, 0, -1, false)
  return vim.fn.sha256(table.concat(lines, "\n"))
end

--- The tokens of an LSP `SemanticTokens.data` (five numbers per token, each
--- place relative to the token before) as `line, start, end, type, modifiers`
--- with byte columns. The server sends no token that spans lines.
---@param data integer[]
---@param encoding string  the offset encoding agreed with the server
---@param line_text fun(line: integer): string  asked only when `encoding` is not utf-8
---@return integer[]
function M.decode(data, encoding, line_text)
  local out, line, start = {}, 0, 0
  local bytes = encoding == "utf-8"
  for i = 1, #data - 4, 5 do
    if data[i] > 0 then
      line, start = line + data[i], data[i + 1]
    else
      start = start + data[i + 1]
    end
    local from, to = start, start + data[i + 2]
    if not bytes then
      local text = line_text(line)
      from = vim.str_byteindex(text, encoding, from, false)
      to = vim.str_byteindex(text, encoding, to, false)
    end
    local n = #out
    out[n + 1], out[n + 2], out[n + 3] = line, from, to
    out[n + 4], out[n + 5] = data[i + 3], data[i + 4]
  end
  return out
end

--- The highlight groups of a token with their priorities, as Neovim's own
--- semantic token highlighting names and ranks them: group, priority, group, ...
---@param entry gsql.colors.Entry
---@param type integer
---@param modifiers integer
---@return table?
local function groups_of(entry, type, modifiers)
  local name = entry.types[type + 1]
  if not name then
    return nil
  end
  local priority = (vim.hl or vim.highlight).priorities.semantic_tokens
  local groups = { "@lsp.type." .. name .. ".gsql", priority }
  for i, modifier in ipairs(entry.modifiers) do
    if bit.band(modifiers, bit.lshift(1, i - 1)) ~= 0 then
      groups[#groups + 1] = "@lsp.mod." .. modifier .. ".gsql"
      groups[#groups + 1] = priority + 1
      groups[#groups + 1] = "@lsp.typemod." .. name .. "." .. modifier .. ".gsql"
      groups[#groups + 1] = priority + 2
    end
  end
  return groups
end

--- What to paint on each line: `{ start, end, groups }` per token.
---@param entry gsql.colors.Entry
---@return table<integer, table[]>
local function marks_by_line(entry)
  local lines, known = {}, {}
  local tokens = entry.tokens
  for i = 1, #tokens - 4, 5 do
    local key = tokens[i + 3] * 65536 + tokens[i + 4]
    if known[key] == nil then
      known[key] = groups_of(entry, tokens[i + 3], tokens[i + 4]) or false
    end
    if known[key] then
      local line = tokens[i]
      lines[line] = lines[line] or {}
      table.insert(lines[line], { tokens[i + 1], tokens[i + 2], known[key] })
    end
  end
  return lines
end

--- Reads what is remembered of the buffer's file; nil when nothing usable is.
---@param buf integer
---@return gsql.colors.Entry?
local function read(buf)
  local file = io.open(file_of(buf), "rb")
  if not file then
    return nil
  end
  local content = file:read("*a")
  file:close()
  local ok, entry = pcall(vim.mpack.decode, content)
  if
    not ok
    or type(entry) ~= "table"
    or entry.v ~= FORMAT
    or type(entry.hash) ~= "string"
    or type(entry.types) ~= "table"
    or type(entry.modifiers) ~= "table"
    or type(entry.tokens) ~= "table"
    or #entry.tokens % 5 ~= 0
  then
    return nil
  end
  return entry
end

--- Drops the files saved longest ago beyond `max_files`, and what an
--- interrupted save left behind.
function M.prune()
  local entries = {}
  for name, kind in vim.fs.dir(M.dir) do
    local path = M.dir .. "/" .. name
    local stat = kind == "file" and uv.fs_stat(path)
    if stat and name:match("%.mpack$") then
      entries[#entries + 1] = { path = path, time = stat.mtime.sec }
    elseif stat and name:match("%.tmp$") and os.time() - stat.mtime.sec > 60 then
      uv.fs_unlink(path)
    end
  end
  table.sort(entries, function(a, b)
    return a.time > b.time
  end)
  for i = M.max_files + 1, #entries do
    uv.fs_unlink(entries[i].path)
  end
end

local pruned = false

--- Writes the entry of the buffer's file, unless that is on disk already.
---@param buf integer
---@param state gsql.colors.State
---@param entry gsql.colors.Entry
local function store(buf, state, entry)
  local path = file_of(buf)
  local old = state.entry
  if
    old
    and old.hash == entry.hash
    and vim.deep_equal(old.tokens, entry.tokens)
    and vim.deep_equal(old.types, entry.types)
    and vim.deep_equal(old.modifiers, entry.modifiers)
  then
    -- Still in use: `prune` keeps the files that were saved last.
    local now = os.time()
    uv.fs_utime(path, now, now, function() end)
    return
  end
  vim.fn.mkdir(M.dir, "p")
  -- Written beside it and moved over it, so that a second Neovim never reads
  -- half an entry.
  local tmp = ("%s.%d.tmp"):format(path, uv.os_getpid())
  local file = io.open(tmp, "wb")
  if not file then
    return
  end
  file:write(vim.mpack.encode(entry))
  file:close()
  if not uv.fs_rename(tmp, path) then
    uv.fs_unlink(tmp)
    return
  end
  state.entry = entry
  if not pruned then
    pruned = true
    vim.defer_fn(M.prune, 5000)
  end
end

--- Takes the remembered colors of the buffer off the screen.
---@param buf integer
local function stop(buf)
  local state = buffers[buf]
  if not (state and state.lines) then
    return
  end
  state.lines = nil
  -- They were painted for one redraw at a time: draw the buffer once more
  -- without them (when a redraw is under way, after it).
  vim.schedule(function()
    if api.nvim_buf_is_valid(buf) then
      pcall(api.nvim__redraw, { buf = buf, valid = false })
    end
  end)
end

--- Starts painting what is remembered of the buffer's text, if anything.
---@param buf integer
---@param state gsql.colors.State
local function recall(buf, state)
  local hash = text_hash(buf)
  local entry = hash and read(buf)
  if not entry or entry.hash ~= hash then
    return
  end
  state.entry = entry
  state.lines = marks_by_line(entry)
  local function done()
    if buffers[buf] == state then
      stop(buf)
    end
  end
  -- Until the server's own colors are drawn; or it never answers.
  vim.schedule(function()
    if buffers[buf] == state and state.lines and api.nvim_buf_is_valid(buf) then
      api.nvim_create_autocmd("LspTokenUpdate", {
        buffer = buf,
        once = true,
        callback = done,
      })
    end
  end)
  vim.defer_fn(done, M.give_up_ms)
end

--- What is known of the buffer, looking at it when it is new.
---@param buf integer
---@param drawing boolean  the buffer is being drawn: paint what is remembered of it
---@return gsql.colors.State|false
local function state_of(buf, drawing)
  local state = buffers[buf]
  if state ~= nil then
    return state
  end
  if not is_gsql(buf) then
    buffers[buf] = false
    return false
  end
  state = { tick = api.nvim_buf_get_changedtick(buf) }
  buffers[buf] = state
  if drawing and not vim.bo[buf].modified then
    recall(buf, state)
  end
  return state
end

--- Paints one part of a token. (A function of the module, for the tests.)
---@param buf integer
---@param line integer
---@param from integer
---@param to integer
---@param group string
---@param priority integer
function M._mark(buf, line, from, to, group, priority)
  api.nvim_buf_set_extmark(buf, ns, line, from, {
    end_col = to,
    hl_group = group,
    priority = priority,
    ephemeral = true,
    strict = false,
  })
end

--- Paints the remembered colors of the lines that are drawn.
---@param buf integer
---@param top integer
---@param bottom integer
local function draw(buf, top, bottom)
  local state = state_of(buf, true)
  if not (state and state.lines) then
    return
  end
  local tick = api.nvim_buf_get_changedtick(buf)
  if tick ~= state.tick then
    -- The tick also moves when the text stays as it is: Neovim raises it once
    -- more when it is done reading a file, after a draw that a BufReadPost
    -- handler asked for. Only an edit moves the places of the colors.
    if text_hash(buf) ~= state.entry.hash then
      return stop(buf)
    end
    state.tick = tick
  end
  for line = top, bottom do
    for _, mark in ipairs(state.lines[line] or {}) do
      local groups = mark[3]
      for i = 1, #groups, 2 do
        M._mark(buf, line, mark[1], mark[2], groups[i], groups[i + 1])
      end
    end
  end
end

--- Called by Neovim for every window it draws.
function M._on_win(_, _, buf, top, bottom)
  if buffers[buf] == false then
    return false
  end
  local ok, err = pcall(draw, buf, top, bottom)
  if not ok then
    buffers[buf] = false
    vim.schedule(function()
      vim.notify_once(
        "gsql: remembered colors are switched off for a buffer: " .. tostring(err),
        vim.log.levels.WARN
      )
    end)
  end
  return false
end

--- Asks the server for the colors of the buffer and keeps them, when the
--- buffer holds what is on disk.
---@param buf integer
---@param client? vim.lsp.Client
function M.remember(buf, client)
  local state = state_of(buf, false)
  if not state or vim.bo[buf].modified then
    return
  end
  client = client or vim.lsp.get_clients({ bufnr = buf, name = SERVER })[1]
  local provider = client and client.server_capabilities.semanticTokensProvider
  local legend = type(provider) == "table" and provider.legend
  if not legend then
    return
  end
  local tick = api.nvim_buf_get_changedtick(buf)
  local hash = text_hash(buf)
  if not hash then
    return
  end
  local params = { textDocument = vim.lsp.util.make_text_document_params(buf) }
  local ok, id = client:request(METHOD, params, function(err, result)
    if err or type(result) ~= "table" or type(result.data) ~= "table" then
      return
    end
    if
      buffers[buf] ~= state
      or not api.nvim_buf_is_loaded(buf)
      or api.nvim_buf_get_changedtick(buf) ~= tick
      or vim.bo[buf].modified
    then
      return
    end
    store(buf, state, {
      v = FORMAT,
      hash = hash,
      types = legend.tokenTypes,
      modifiers = legend.tokenModifiers,
      tokens = M.decode(result.data, client.offset_encoding, function(line)
        return api.nvim_buf_get_lines(buf, line, line + 1, false)[1] or ""
      end),
    })
  end, buf)
  if ok and id then
    ours[client.id .. ":" .. id] = true
  end
end

--- How many files are remembered.
---@return integer
function M.count()
  local n = 0
  for name, kind in vim.fs.dir(M.dir) do
    if kind == "file" and name:match("%.mpack$") then
      n = n + 1
    end
  end
  return n
end

M.enabled = false

function M.setup()
  if M.enabled then
    return
  end
  M.enabled = true
  -- A buffer that the server is attached to may show its colors already.
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if
      api.nvim_buf_is_loaded(buf)
      and #vim.lsp.get_clients({ bufnr = buf, name = SERVER }) > 0
    then
      state_of(buf, false)
    end
  end
  api.nvim_set_decoration_provider(ns, { on_win = M._on_win })

  local group = api.nvim_create_augroup("gsql_colors", { clear = true })
  api.nvim_create_autocmd("LspRequest", {
    group = group,
    callback = function(ev)
      local request = ev.data.request
      if request.method ~= METHOD then
        return
      end
      local key = ev.data.client_id .. ":" .. ev.data.request_id
      if request.type ~= "complete" then
        if request.type == "cancel" then
          ours[key] = nil
        end
        return
      end
      if ours[key] then
        ours[key] = nil
        return
      end
      local client = vim.lsp.get_client_by_id(ev.data.client_id)
      if not client or client.name ~= SERVER then
        return
      end
      -- Neovim has the colors of the server. They are drawn in a moment, and
      -- `LspTokenUpdate` then takes the remembered ones off; this is for a
      -- screen that shows no colored word.
      local state = buffers[ev.buf]
      if state and state.lines then
        vim.defer_fn(function()
          if buffers[ev.buf] == state then
            stop(ev.buf)
          end
        end, 1000)
      end
      M.remember(ev.buf, client)
    end,
  })
  api.nvim_create_autocmd("LspAttach", {
    group = group,
    callback = function(ev)
      local client = vim.lsp.get_client_by_id(ev.data.client_id)
      if not client or client.name ~= SERVER then
        return
      end
      -- After the other handlers of LspAttach, which may switch the colors of
      -- the server off: then nothing would take the remembered ones off.
      vim.schedule(function()
        local state = buffers[ev.buf]
        if not (state and state.lines) then
          return
        end
        local on = client.server_capabilities.semanticTokensProvider ~= nil
        if on and vim.lsp.semantic_tokens.is_enabled then
          on = vim.lsp.semantic_tokens.is_enabled({ bufnr = ev.buf })
        end
        if not on then
          stop(ev.buf)
        end
      end)
    end,
  })
  api.nvim_create_autocmd("BufWritePost", {
    group = group,
    callback = function(ev)
      if buffers[ev.buf] ~= false and is_gsql(ev.buf) then
        M.remember(ev.buf)
      end
    end,
  })
  -- A text that was read again (`:edit!`, or a file that changed on disk) is
  -- looked at again, and so is a buffer whose file type became gsql after it
  -- was drawn. Not a text that is read for the first time and was drawn
  -- meanwhile, by a BufReadPost handler that ran before this one: what was
  -- found of it stays.
  api.nvim_create_autocmd("BufReadPost", {
    group = group,
    callback = function(ev)
      local state = buffers[ev.buf]
      if state and state.tick ~= api.nvim_buf_get_changedtick(ev.buf) then
        stop(ev.buf)
        buffers[ev.buf] = nil
      end
    end,
  })
  api.nvim_create_autocmd("FileType", {
    group = group,
    pattern = "gsql",
    callback = function(ev)
      if buffers[ev.buf] == false then
        buffers[ev.buf] = nil
      end
    end,
  })
  api.nvim_create_autocmd({ "BufUnload", "BufWipeout" }, {
    group = group,
    callback = function(ev)
      buffers[ev.buf] = nil
    end,
  })
end

return M
