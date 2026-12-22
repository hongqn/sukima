-- sukima macOS URL router for Hammerspoon (~/.hammerspoon/init.lua).
--
-- Usage:
--   local sukima = dofile(os.getenv("HOME") .. "/.config/sukima/hammerspoon.lua")
--   sukima.install({
--     browser_bundle = "com.google.Chrome",
--   })

local M = {}

local function resolve_bin(explicit)
  if explicit and explicit ~= "" then
    return explicit
  end
  local home = os.getenv("HOME") or ""
  for _, path in ipairs({
    home .. "/.local/bin/sukima",
    home .. "/.cargo/bin/sukima",
    "/opt/homebrew/bin/sukima",
    "/usr/local/bin/sukima",
  }) do
    local f = io.open(path, "r")
    if f then
      f:close()
      return path
    end
  end
  return "/opt/homebrew/bin/sukima"
end

local function is_tracked_work_link(url)
  if url:match("^https?://github%.com/[^/]+/[^/]+/pull/%d+") then
    return true
  end
  if url:match("^https?://github%.com/[^/]+/[^/]+/issues/%d+") then
    return true
  end
  if url:match("^https?://github%.com/[^/]+/[^/]+/blob/[^/]+/.+%.md") or url:match("^https?://github%.com/[^/]+/[^/]+/blob/[^/]+/.+%.markdown") then
    return true
  end
  if url:match("^https?://linear%.app/[^/]+/issue/[%a][%w]*%-%d+") then
    return true
  end
  return false
end

local function is_from_bundle(sender_pid, bundle_id)
  local front = hs.application.frontmostApplication()
  if front and front:bundleID() == bundle_id then
    return true
  end
  if sender_pid then
    local sender = hs.application.applicationForPID(sender_pid)
    if sender and sender:bundleID() == bundle_id then
      return true
    end
  end
  return false
end

function M.install(opts)
  opts = opts or {}
  local bin = resolve_bin(opts.bin)
  local browser_bundle = opts.browser_bundle or "com.google.Chrome"
  local rex_bundle = opts.rex_bundle or "com.superlogical.rex"

  hs.urlevent.httpCallback = function(_scheme, _host, _params, full_url, sender_pid)
    if not full_url or full_url == "" then
      return
    end

    -- Explicit request from sukima TUI (`o` key): always go to browser with tab dedup.
    if full_url:sub(-15) == "#sukima-browser" then
      local clean = full_url:sub(1, -16)
      hs.task.new(bin, nil, { "browser", clean }):start()
      return
    end
    if full_url:sub(-11) == "#rex-chrome" then
      local clean = full_url:sub(1, -12)
      hs.task.new(bin, nil, { "browser", clean }):start()
      return
    end

    if is_tracked_work_link(full_url) then
      if is_from_bundle(sender_pid, rex_bundle) then
        hs.task.new(bin, nil, { "open", full_url, "--mux", "rex" }):start()
      else
        hs.task.new(bin, nil, { "browser", full_url }):start()
      end
      return
    end

    hs.urlevent.openURLWithBundle(full_url, browser_bundle)
  end

  if opts.set_default ~= false then
    if hs.urlevent.getDefaultHandler("http") ~= "org.hammerspoon.Hammerspoon" then
      hs.urlevent.setDefaultHandler("http")
    end
  end
end

return M
