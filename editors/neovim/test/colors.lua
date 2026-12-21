-- The colors that are painted before the server answers (lua/gsql/colors.lua):
-- what is kept of a file, when it is painted, and when it is taken off again.
--
--   GSQL_LSP_BIN=target/debug/gsql-lsp nvim --headless --clean -u NONE -l editors/neovim/test/colors.lua

local plugin_dir =
  vim.fn.fnamemodify(debug.getinfo(1, "S").source:sub(2), ":p:h:h")
vim.opt.rtp:prepend(plugin_dir)
vim.cmd("runtime! ftdetect/gsql.lua")
vim.cmd("runtime! plugin/gsql.lua")

local failures = 0
local function check(condition, message)
  if condition then
    print("ok   " .. message)
  else
    failures = failures + 1
    print("FAIL " .. message)
  end
end

local function finish()
  print(
    failures == 0 and "all checks passed" or (failures .. " check(s) failed")
  )
  vim.cmd(failures == 0 and "qall!" or "cquit!")
end

local uv = vim.uv
local gsql = require("gsql")
local colors = require("gsql.colors")
-- Never the cache of the person who runs the tests.
local kept = vim.fn.tempname() .. "/colors"
colors.dir = kept

--- Every mark that the module paints, in place of the real ones (which are
--- only allowed while Neovim draws, and a headless Neovim never does).
local painted = {}
colors._mark = function(_, line, from, to, group, priority)
  painted[#painted + 1] =
    { line = line, from = from, to = to, group = group, priority = priority }
end
local function draw(b)
  painted = {}
  colors._on_win(nil, nil, b, 0, vim.api.nvim_buf_line_count(b))
  return painted
end

--- When switched on: draws a GSQL file while it is read, as a plugin does that
--- shows a file before the rest of the start-up (the quickfile of snacks.nvim).
--- Set up before the plugin, so that it runs before the plugin's own handler.
local draw_while_reading, drawn_while_reading = false, nil
vim.api.nvim_create_autocmd("BufReadPost", {
  pattern = "*.gsql",
  callback = function(ev)
    if draw_while_reading then
      drawn_while_reading = #draw(ev.buf)
    end
  end,
})

-- Reading the answer of the server ------------------------------------------

-- Three tokens, each placed relative to the one before: two on line 0, one on line 2.
local decoded = colors.decode(
  { 0, 4, 3, 1, 0, 0, 5, 2, 4, 1, 2, 1, 6, 5, 5 },
  "utf-8",
  function()
    error("the text is not needed for utf-8")
  end
)
check(
  vim.deep_equal(decoded, { 0, 4, 7, 1, 0, 0, 9, 11, 4, 1, 2, 1, 7, 5, 5 }),
  "relative places become line, start and end: " .. vim.inspect(decoded)
)
-- In utf-16 `é` is one unit (two bytes) and `😀` two (four bytes).
decoded = colors.decode({ 0, 4, 3, 1, 0 }, "utf-16", function()
  return "é😀 abc"
end)
check(
  vim.deep_equal(decoded, { 0, 7, 10, 1, 0 }),
  "utf-16 places become byte columns: " .. vim.inspect(decoded)
)

-- Switched off ----------------------------------------------------------------

gsql.setup({ lsp = false, parser = false, remember_colors = false })
check(not colors.enabled, "remember_colors = false leaves it off")

-- With the server -------------------------------------------------------------

local root = vim.fn.tempname()
vim.fn.mkdir(root .. "/.git", "p")
vim.fn.writefile({
  "CREATE VERTEX Person (PRIMARY_ID id STRING, name STRING, age INT)",
  "CREATE UNDIRECTED EDGE Friendship (FROM Person, TO Person, since DATETIME)",
  "CREATE GRAPH Social (Person, Friendship)",
}, root .. "/schema.gsql")
local query = root .. "/query.gsql"
local text = {
  "CREATE QUERY friends(VERTEX<Person> p) FOR GRAPH Social {",
  "  SumAccum<INT> @@count;",
  "  Start = {p};",
  "  Result = SELECT t FROM Start:s -(Friendship:e)- Person:t",
  "           ACCUM @@count += 1;",
  "  PRINT Result, @@count;",
  "}",
}
vim.fn.writefile(text, query)

local bin = vim.fn.fnamemodify(vim.env.GSQL_LSP_BIN or "gsql-lsp", ":p")
gsql.setup({ cmd = { bin }, parser = false })
check(colors.enabled, "setup() switches it on")

--- The one entry that is kept, decoded, and its bytes.
local function entry()
  for name in vim.fs.dir(kept) do
    if name:match("%.mpack$") then
      local file = assert(io.open(kept .. "/" .. name, "rb"))
      local content = file:read("*a")
      file:close()
      return vim.mpack.decode(content), content
    end
  end
end

local function hash_of(lines)
  return vim.fn.sha256(table.concat(lines, "\n"))
end

local function attached(buf)
  return #vim.lsp.get_clients({ bufnr = buf, name = "gsql_lsp" }) > 0
end

vim.cmd("edit " .. query)
local buf = vim.api.nvim_get_current_buf()
check(vim.wait(10000, function()
  return attached(buf)
end), "the server attaches")

check(
  vim.wait(10000, function()
    return colors.count() == 1
  end, 20),
  "the colors of an opened file are kept"
)
local first, bytes = entry()
check(first and first.hash == hash_of(text), "... under the hash of its text")
check(
  bytes
    and not bytes:find("Friendship", 1, true)
    and not bytes:find("count", 1, true),
  "... without any of its text"
)

local direct = vim.lsp.buf_request_sync(
  buf,
  "textDocument/semanticTokens/full",
  { textDocument = vim.lsp.util.make_text_document_params(buf) },
  5000
)
local sent
for _, response in pairs(direct or {}) do
  sent = response.result and response.result.data
end
check(
  first and sent and #first.tokens == #sent and #sent > 0,
  "... one for every token of the server ("
    .. (sent and #sent / 5 or "?")
    .. ")"
)

--- The token that is kept at a place, as its type and modifiers.
local function kept_at(e, line, col)
  for i = 1, #e.tokens, 5 do
    if e.tokens[i] == line and e.tokens[i + 1] <= col and col < e.tokens[i + 2] then
      local modifiers = {}
      for n, name in ipairs(e.modifiers) do
        if bit.band(e.tokens[i + 4], bit.lshift(1, n - 1)) ~= 0 then
          modifiers[#modifiers + 1] = name
        end
      end
      return e.types[e.tokens[i + 3] + 1], modifiers
    end
  end
end
local kind, modifiers = kept_at(first or { tokens = {} }, 2, 11)
check(kind == "parameter", "`p` in the body is kept as a parameter: " .. tostring(kind))
kind, modifiers = kept_at(first or { tokens = {} }, 0, 36)
check(
  kind == "parameter" and vim.deep_equal(modifiers, { "declaration" }),
  "`p` in the signature is kept as a parameter that is declared: "
    .. tostring(kind)
    .. " "
    .. vim.inspect(modifiers)
)

-- What Neovim itself paints for the two, to compare with below.
vim.wait(5000, function()
  return #vim.inspect_pos(buf, 2, 11).semantic_tokens > 0
    and #vim.inspect_pos(buf, 0, 36).semantic_tokens > 0
end)
local function neovim_paints(line, col)
  local groups = {}
  for _, mark in ipairs(vim.inspect_pos(buf, line, col).semantic_tokens) do
    groups[mark.opts.hl_group] = mark.opts.priority
  end
  return groups
end
local theirs = { body = neovim_paints(2, 11), signature = neovim_paints(0, 36) }

-- Painting --------------------------------------------------------------------

local function painted_at(line, col)
  local groups = {}
  for _, mark in ipairs(painted) do
    if mark.line == line and mark.from <= col and col < mark.to then
      groups[mark.group] = mark.priority
    end
  end
  return groups
end

check(#draw(buf) == 0, "nothing is painted over the colors of a server that answered")

--- Closes the file and opens it again without a server, as at the next start
--- of Neovim before the server has answered.
local function reopen()
  vim.lsp.enable("gsql_lsp", false)
  for _, client in ipairs(vim.lsp.get_clients({ name = "gsql_lsp" })) do
    client:stop(true)
  end
  vim.wait(5000, function()
    return #vim.lsp.get_clients({ name = "gsql_lsp" }) == 0
  end)
  vim.cmd("silent! bwipeout! " .. vim.fn.fnameescape(query))
  vim.cmd("edit " .. query)
  return vim.api.nvim_get_current_buf()
end

buf = reopen()
check(not attached(buf), "(the file is open again, without a server)")
draw(buf)
check(
  #painted > 0 and vim.deep_equal(painted_at(2, 11), theirs.body),
  "the same text is painted as Neovim paints the answer of the server: "
    .. vim.inspect(painted_at(2, 11))
    .. " and "
    .. vim.inspect(theirs.body)
)
check(
  vim.deep_equal(painted_at(0, 36), theirs.signature)
    and painted_at(0, 36)["@lsp.typemod.parameter.declaration.gsql"] ~= nil,
  "... with its modifiers: " .. vim.inspect(painted_at(0, 36))
)
local tokens_kept = first and #first.tokens / 5 or -1
local types_painted = 0
for _, mark in ipairs(painted) do
  if mark.group:match("^@lsp%.type%.") then
    types_painted = types_painted + 1
  end
end
check(types_painted == tokens_kept, "... every token of it (" .. types_painted .. ")")
check(#draw(buf) > 0, "... at every redraw")

-- Taken off -------------------------------------------------------------------

vim.api.nvim_buf_set_lines(buf, 0, 0, false, { "// a line on top" })
check(#draw(buf) == 0, "an edit takes the remembered colors off")
vim.cmd("silent! undo")
check(#draw(buf) == 0, "... for good")

buf = reopen()
check(#draw(buf) > 0, "(painted again after reopening)")
vim.wait(50) -- the listener for the server's colors is set up after the draw
vim.api.nvim_exec_autocmds("LspTokenUpdate", { buffer = buf, modeline = false })
check(#draw(buf) == 0, "the colors of the server take the remembered ones off")

colors.give_up_ms = 100
buf = reopen()
check(#draw(buf) > 0, "(painted again after reopening)")
vim.wait(400)
check(#draw(buf) == 0, "a server that never answers: they are taken off after a while")
colors.give_up_ms = 10000

-- Neovim raises the tick of a buffer once more when it is done reading the
-- file: a text that was drawn before that is still the same text.
draw_while_reading = true
buf = reopen()
draw_while_reading = false
check(
  (drawn_while_reading or 0) > 0,
  "a file is painted when it is drawn while it is read"
)
check(
  #draw(buf) == drawn_while_reading,
  "... and stays painted when Neovim is done reading it"
)

local changed = vim.deepcopy(text)
table.insert(changed, 2, "  // a comment that was added outside Neovim")
vim.fn.writefile(changed, query)
buf = reopen()
check(#draw(buf) == 0, "a file that changed outside Neovim is not painted")

vim.cmd("edit " .. root .. "/notes.txt")
local notes = vim.api.nvim_get_current_buf()
check(
  #draw(notes) == 0 and colors._buffers[notes] == false,
  "a file that is not GSQL is left alone"
)

-- Kept up to date ---------------------------------------------------------------

vim.lsp.enable("gsql_lsp")
vim.cmd("silent! bwipeout! " .. vim.fn.fnameescape(query))
vim.cmd("edit " .. query)
buf = vim.api.nvim_get_current_buf()
check(
  vim.wait(10000, function()
    local e = entry()
    return e ~= nil and e.hash == hash_of(changed)
  end, 20),
  "the changed file is remembered once the server has answered"
)
check(colors.count() == 1, "... in place of what was kept of it")

table.insert(changed, 3, "  // and one that was typed")
vim.api.nvim_buf_set_lines(buf, 0, -1, false, changed)
vim.wait(300)
check(
  entry().hash ~= hash_of(changed),
  "a text that is not written yet is not remembered"
)
vim.cmd("silent write")
check(
  vim.wait(10000, function()
    return entry().hash == hash_of(changed)
  end, 20),
  "... and is once it is written"
)

-- Not without end ---------------------------------------------------------------

colors.dir = vim.fn.tempname() .. "/colors"
vim.fn.mkdir(colors.dir, "p")
colors.max_files = 3
local now = os.time()
local function make(name, age)
  local path = colors.dir .. "/" .. name
  vim.fn.writefile({ "x" }, path)
  uv.fs_utime(path, now - age, now - age)
end
for i = 1, 5 do
  make(("file%d.mpack"):format(i), i * 100)
end
make("half-written.1.tmp", 3600)
make("being-written.2.tmp", 0)
colors.prune()
local left = {}
for name in vim.fs.dir(colors.dir) do
  left[#left + 1] = name
end
table.sort(left)
check(
  vim.deep_equal(
    left,
    { "being-written.2.tmp", "file1.mpack", "file2.mpack", "file3.mpack" }
  ),
  "only the files saved last are kept, and nothing of an interrupted save: "
    .. vim.inspect(left)
)

finish()
