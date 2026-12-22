-- sukima integration for Rex (~/.config/rex/init.lua).
--
-- Usage in ~/.config/rex/init.lua:
--   local sukima = dofile(os.getenv("HOME") .. "/.config/sukima/rex.lua")
--   sukima.setup()
--
-- Or customize:
--   sukima.setup({
--     bin = "/opt/homebrew/bin/sukima",
--     key = "shift+cmd+o",
--   })

local M = {}

local function resolve_bin(explicit)
  if explicit and explicit ~= "" then
    return explicit
  end
  local home = os.getenv("HOME") or ""
  local candidates = {
    home .. "/.local/bin/sukima",
    home .. "/.cargo/bin/sukima",
    "/opt/homebrew/bin/sukima",
    "/usr/local/bin/sukima",
    "sukima",
  }
  for _, path in ipairs(candidates) do
    local f = io.open(path, "r")
    if f then
      f:close()
      return path
    end
  end
  return "sukima"
end

local function pick_screen_link(ctx, bin)
  if not ctx.block_id then
    return nil, "no active terminal block"
  end
  local screen, err = rex.block.call("com.superlogical.terminal", "format", {
    block_id = ctx.block_id,
    format = "text",
    unwrap = true,
    trim = true,
    max_bytes = 262144,
  })
  if not screen or type(screen.content) ~= "string" then
    return nil, "failed to read terminal screen: " .. tostring(err)
  end

  local pwd_info = rex.block.call("com.superlogical.terminal", "pwd", {
    block_id = ctx.block_id,
  })
  local cwd = (type(pwd_info) == "table" and type(pwd_info.pwd) == "string") and pwd_info.pwd or ""

  -- Write screen text to a private temp file and let `sukima extract` parse it.
  local tmp = os.tmpname()
  local wf = io.open(tmp, "w")
  if not wf then
    return nil, "failed to create temp file"
  end
  wf:write(screen.content)
  wf:close()

  local extract_cmd = { bin, "extract", "--format", "json", "--file", tmp }
  if cwd ~= "" then
    table.insert(extract_cmd, "--cwd")
    table.insert(extract_cmd, cwd)
  end
  local res, exec_err = rex.exec(extract_cmd, { timeout = 5 })
  os.remove(tmp)

  if not res or not res.ok or not res.stdout then
    local detail = exec_err
    if (not detail or detail == "") and res and type(res.stderr) == "string" and res.stderr ~= "" then
      detail = res.stderr
    end
    local msg = detail and detail ~= ""
      and ("sukima extract failed: " .. tostring(detail))
      or "sukima extract failed"
    if type(rex.log) == "table" and type(rex.log.warn) == "function" then
      pcall(rex.log.warn, msg)
    elseif type(rex.log) == "function" then
      pcall(rex.log, "warn", msg)
    end
    return nil, msg
  end

  local items = rex.json.decode(res.stdout)
  if type(items) ~= "table" or #items == 0 then
    return nil, nil
  end
  if #items == 1 then
    return items[1].id, nil
  end

  local chosen, why = rex.ui.pick({
    title = "Open PR / Linear Issue / Markdown in Sukima",
    placeholder = "Filter by PR #, repo, Linear ID, or .md file…",
    items = items,
  })
  if not chosen then
    return nil, why
  end
  return chosen, nil
end

function M.setup(opts)
  opts = opts or {}
  local bin = resolve_bin(opts.bin)
  local key = opts.key or "shift+cmd+o"

  rex.action({
    name = "sukima_open_screen_link",
    title = "Sukima: Open PR / Linear Issue in Pane",
    description = "Extract GitHub PR, GitHub Issue, and Linear Issue links/IDs from the screen and open one in a split pane.",
    category = "Pane",
    keywords = "sukima pr pull request linear issue link url tui pane viewer open",
    run = function(ctx)
      local chosen, err = pick_screen_link(ctx, bin)
      if not chosen then
        return { opened = false, reason = err or "no_links_found" }
      end

      local cmd = {
        bin,
        "open",
        chosen,
        "--mux",
        "rex",
        "--session",
        ctx.session_id or "",
        "--block",
        ctx.block_id or "",
      }
      if ctx.server and ctx.server ~= "" then
        table.insert(cmd, "--server")
        table.insert(cmd, ctx.server)
      end

      pcall(rex.exec.start, cmd, {
        detach = true,
        env = { REX_SERVER = false, REX_SESSION = false, REX_BLOCK = false },
      })
      return { opened = true, target = chosen }
    end,
  })

  rex.action({
    name = "sukima_open_screen_link_in_browser",
    title = "Sukima: Focus / Open PR or Linear Issue in Browser",
    description = "Extract GitHub PR and Linear links from the screen and focus the existing browser tab (or open a new one).",
    category = "Pane",
    keywords = "sukima pr pull request linear issue chrome browser tab focus dedup open",
    run = function(ctx)
      local chosen, err = pick_screen_link(ctx, bin)
      if not chosen then
        return { opened = false, reason = err or "no_links_found" }
      end
      pcall(rex.exec.start, { bin, "browser", chosen }, { detach = true })
      return { opened = true, target = chosen }
    end,
  })

  if key and key ~= "" then
    rex.bind(key, "sukima_open_screen_link")
  end
end

return M
