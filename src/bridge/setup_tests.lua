-- Drives Neovide's own Lua in a headless nvim for the unit tests in `setup.rs`:
--
--     nvim --clean --headless -n -i NONE -l setup_tests.lua <case> <lua dir> [macunix]
--
-- A session is set up the way the bridge does it (the attach record first in attach mode, then
-- `g:neovide`, `init.lua`, the settings' initial values and the background), with Neovide's
-- notifications and requests kept here instead of sent. The case prints "ok" when it held; a failed
-- assertion ends nvim with an error and the message.
local case, lua_dir, macunix = arg[1], arg[2], tonumber(arg[3] or "0")
-- `-l` runs with 'verbose' 1, which adds "Last set from" lines to function listings.
vim.o.verbose = 0

local function load(name)
    return assert(loadfile(lua_dir .. "/" .. name))
end

local sent = {}
vim.rpcnotify = function(chan, method, ...)
    sent[#sent + 1] = { chan = chan, method = method, args = { ... } }
    return true
end
vim.rpcrequest = function(chan, method, ...)
    sent[#sent + 1] = { chan = chan, method = method, args = { ... } }
    return vim.NIL
end

local real_has = vim.fn.has
vim.fn.has = function(feature)
    if feature == "macunix" or feature == "mac" then
        return macunix
    end
    return real_has(feature)
end

local function count_sent(method)
    local n = 0
    for _, s in ipairs(sent) do
        if s.method == method then
            n = n + 1
        end
    end
    return n
end

local GLOBAL_SETTINGS = { "scale_factor", "fullscreen", "cursor_animation_length", "proxy_icon" }
local OPTION_SETTINGS = { "guifont", "linespace", "lines", "columns" }

-- One session as the bridge sets it up; `attached` runs the record first.
local function session(chan, attached)
    if attached then
        assert(load("attach_record.lua")({ chan = chan }))
    end
    vim.g.neovide = true
    load("init.lua")({
        neovide_channel_id = chan,
        neovide_version = "test",
        config_path = "",
        register_clipboard = false,
        register_right_click = false,
        remote = attached,
        attached = attached,
        enable_focus_command = false,
        global_variable_settings = GLOBAL_SETTINGS,
        option_settings = OPTION_SETTINGS,
    })
    -- The settings' initial values: each variable nvim does not have gets the default.
    for _, name in ipairs(GLOBAL_SETTINGS) do
        if vim.g["neovide_" .. name] == nil then
            vim.g["neovide_" .. name] = name == "scale_factor" and 1.0 or false
        end
    end
    if _G.neovide.private.can_set_background("light") then
        vim.o.background = "light"
    end
    -- The host writes a window state back into its variable while attached.
    vim.g.neovide_fullscreen = true
end

local function cleanup(chan)
    local record = rawget(_G, "__neovide_attach")
    if type(record) ~= "table" then
        return false
    end
    return record.cleanup(chan)
end

-- The leftover snapshot: what a takeover must leave as it found it.
local function snapshot()
    local done = false
    vim.schedule(function()
        done = true
    end)
    assert(vim.wait(1000, function()
        return done
    end, 10))
    local function keys(t)
        local out = {}
        for k in pairs(t) do
            out[#out + 1] = k
        end
        table.sort(out)
        return out
    end
    local function plain(x)
        if type(x) == "function" then
            return tostring(x)
        end
        if type(x) ~= "table" then
            return x
        end
        local out = {}
        for k, v in pairs(x) do
            out[k] = plain(v)
        end
        return out
    end
    local options = { global = {}, window = {}, buffer = {} }
    for name in pairs(vim.api.nvim_get_all_options_info()) do
        for scope, o in pairs({ global = { scope = "global" }, window = { win = 0 }, buffer = { buf = 0 } }) do
            local ok, value = pcall(vim.api.nvim_get_option_value, name, o)
            if ok then
                options[scope][name] = value
            end
        end
    end
    local maps = {}
    for _, mode in ipairs({ "n", "v", "x", "s", "o", "i", "l", "c", "t" }) do
        local items = vim.api.nvim_get_keymap(mode)
        table.sort(items, function(a, b)
            return a.lhs < b.lhs
        end)
        maps[mode] = plain(items)
    end
    local autocmds = {}
    for _, a in ipairs(vim.api.nvim_get_autocmds({})) do
        autocmds[a.event] = autocmds[a.event] or {}
        table.insert(autocmds[a.event], plain(a))
    end
    local groups = {}
    for _, group in ipairs(vim.fn.getcompletion("", "augroup")) do
        if pcall(vim.api.nvim_get_autocmds, { group = group }) then
            groups[#groups + 1] = group
        end
    end
    local handles = 0
    vim.uv.walk(function(h)
        if not h:is_closing() then
            handles = handles + 1
        end
    end)
    return plain({
        globals = vim.fn.eval("g:"),
        commands = vim.api.nvim_get_commands({ builtin = false }),
        augroups = groups,
        autocmds = autocmds,
        maps = maps,
        options = options,
        highlights = vim.api.nvim_get_hl(0, {}),
        functions = vim.fn.execute("function"),
        global_keys = keys(_G),
        handles = handles,
        modules = keys(package.loaded),
    })
end

local function assert_same(before, after, what)
    local function walk(a, b, path)
        if type(a) == "table" and type(b) == "table" then
            for k, v in pairs(a) do
                walk(v, b[k], path .. "." .. tostring(k))
            end
            for k, v in pairs(b) do
                if a[k] == nil then
                    walk(nil, v, path .. "." .. tostring(k))
                end
            end
        elseif a ~= b then
            error(("%s: %s was %s, is %s"):format(what, path, vim.inspect(a), vim.inspect(b)), 0)
        end
    end
    walk(before, after, "nvim")
end

local function neovide_autocmds()
    local n = 0
    for _, a in ipairs(vim.api.nvim_get_autocmds({})) do
        if a.group_name and a.group_name:sub(1, 7) == "Neovide" then
            n = n + 1
        end
    end
    return n
end

-- The person's own state before the attach, some of which the session changes.
local function persons_state()
    vim.o.lazyredraw = true
    vim.o.termguicolors = false
    vim.g.neovide_scale_factor = 1.5
    vim.g.persons_own = "kept"
    vim.api.nvim_create_autocmd("BufEnter", { group = vim.api.nvim_create_augroup("Persons", {}), command = "let x = 1" })
end

local cases = {}

function cases.attach_then_cleanup_leaves_the_snapshot_equal()
    persons_state()
    snapshot()
    local before = snapshot()

    session(42, true)
    assert(vim.g.neovide == true and vim.g.neovide_channel_id == 42, "the session's variables are in")
    assert(vim.o.lazyredraw == false and vim.o.termguicolors == true and vim.o.background == "light")
    assert(vim.api.nvim_get_commands({})["NeovideFocus"], "the session's commands are in")
    assert(neovide_autocmds() > 0, "the session's autocommands are in")
    vim.g.neovide_scale_factor = 2
    assert(count_sent("setting_changed") >= 1, "the session watches its variables")

    assert(cleanup(43) == false, "a cleanup for another channel acted")
    assert(vim.g.neovide == true, "a cleanup for another channel changed the nvim")

    assert(cleanup(42) == true, "the cleanup for the session's channel did not act")
    assert(rawget(_G, "__neovide_attach") == nil, "the record outlived its cleanup")
    assert_same(before, snapshot(), "after the cleanup")
    assert(cleanup(42) == false, "a second cleanup acted")

    local notified = count_sent("setting_changed")
    vim.g.neovide_scale_factor = 3
    assert(count_sent("setting_changed") == notified, "a watcher outlived the cleanup")
end

function cases.a_second_attach_replaces_the_forks_autocommands()
    persons_state()
    snapshot()
    local before = snapshot()

    session(42, true)
    local first = neovide_autocmds()
    session(44, true)
    assert(neovide_autocmds() == first, ("a second attach added autocommands: %d, then %d"):format(first, neovide_autocmds()))
    assert(#vim.api.nvim_get_autocmds({ event = "VimLeavePre", group = "Neovide" }) == 1, "two quit handlers")

    local notified = count_sent("setting_changed")
    vim.g.neovide_scale_factor = 2.5
    assert(count_sent("setting_changed") == notified + 1, "the first attach's watchers still fire")

    assert(cleanup(42) == false, "the first attach's cleanup acted for the second")
    assert(cleanup(44) == true)
    assert_same(before, snapshot(), "after the second attach's cleanup")
end

-- nvim sets `v:event.chan` for `UILeave`; here a UI's leave is played with that one key.
local function ui_leave(chan)
    local real_v = vim.v
    vim.v = setmetatable({ event = { chan = chan } }, { __index = real_v })
    local ok, err = pcall(vim.api.nvim_exec_autocmds, "UILeave", {})
    vim.v = real_v
    assert(ok, err)
end

function cases.the_record_goes_when_its_ui_leaves()
    persons_state()
    snapshot()
    local before = snapshot()

    session(42, true)
    ui_leave(43)
    assert(rawget(_G, "__neovide_attach") ~= nil, "another UI's leave took the record out")
    assert(vim.g.neovide == true, "another UI's leave changed the nvim")

    ui_leave(42)
    assert(rawget(_G, "__neovide_attach") == nil, "the record outlived its UI")
    -- nvim's own `UILeave` handler sets `g:termfeatures` for any UI; that is not the attach's.
    vim.g.termfeatures = nil
    assert_same(before, snapshot(), "after the UI left")
    assert(cleanup(42) == false, "a cleanup after the UI left acted")
end

-- A launch that ends after the record and before its UI attaches: nothing reports a UI leaving, so the
-- record's own look at its channel takes it out once that channel is gone.
function cases.the_record_goes_when_its_channel_ends_before_a_ui()
    persons_state()
    snapshot()
    local before = snapshot()

    local server = vim.fn.serverstart()
    local chan = vim.fn.sockconnect("pipe", server, { rpc = true })
    assert(chan > 0, "a channel to this nvim")
    session(chan, true)
    assert(rawget(_G, "__neovide_attach") ~= nil, "the record is made")
    assert(not vim.wait(800, function()
        return rawget(_G, "__neovide_attach") == nil
    end, 50), "the record went while its channel was open")

    vim.fn.chanclose(chan)
    assert(vim.wait(2000, function()
        return rawget(_G, "__neovide_attach") == nil
    end, 50), "the record outlived its channel")
    vim.fn.serverstop(server)
    vim.g.termfeatures = nil
    assert_same(before, snapshot(), "after the channel ended")
end

local PERSONS_WATCH_GLOBAL = [[
function! WatchGlobal(variable, callback) abort
  let g:persons_watch = a:variable
endfunction
]]

function cases.a_persons_own_watchglobal_is_put_back()
    vim.api.nvim_exec2(PERSONS_WATCH_GLOBAL, {})
    vim.api.nvim_create_user_command("NeovideFocus", "let g:persons_focus = 1", {})
    local listing = vim.api.nvim_exec2("function WatchGlobal", { output = true }).output
    snapshot()
    local before = snapshot()

    session(42, true)
    local during = vim.api.nvim_exec2("function WatchGlobal", { output = true }).output
    assert(during:find("dictwatcheradd", 1, true), "the session uses its own WatchGlobal")
    assert(
        vim.api.nvim_get_commands({})["NeovideFocus"].definition == "let g:persons_focus = 1",
        "the person's command was replaced"
    )

    assert(cleanup(42))
    assert(
        vim.api.nvim_exec2("function WatchGlobal", { output = true }).output == listing,
        "WatchGlobal is not the person's again"
    )
    assert_same(before, snapshot(), "after the cleanup")
    vim.fn.WatchGlobal("anything", "")
    assert(vim.g.persons_watch == "anything", "the person's WatchGlobal does not do what it did")
end

function cases.no_d_q_map_in_attach_mode_even_on_macunix()
    assert(vim.fn.has("macunix") == 1, "the case needs has('macunix') answering 1")
    local function d_q_modes()
        local mapped = {}
        for _, mode in ipairs({ "n", "i", "c", "v", "o", "t", "l" }) do
            if next(vim.fn.maparg("<D-q>", mode, false, true)) ~= nil then
                mapped[#mapped + 1] = mode
            end
        end
        return table.concat(mapped, ",")
    end
    session(42, true)
    assert(d_q_modes() == "", "attach mode maps <D-q> in " .. d_q_modes())
    assert(cleanup(42))
    -- The same Lua without attach mode does map it here, so the stub is what macOS would answer.
    session(42, false)
    assert(d_q_modes() == "n,i,c,v,o,t,l", "without attach mode <D-q> is mapped in " .. d_q_modes())
end

function cases.quit_in_attach_mode_closes_the_channel_and_nvim_lives()
    local address = vim.v.servername ~= "" and vim.v.servername or vim.fn.serverstart()
    local function open_channel()
        return vim.fn.sockconnect("pipe", address, { rpc = true })
    end
    local function is_open(chan)
        return vim.api.nvim_get_chan_info(chan).id ~= nil
    end
    local asked, commands = {}, {}
    local real_cmd, real_confirm = vim.cmd, vim.fn.confirm
    vim.cmd = function(command)
        commands[#commands + 1] = command
    end
    vim.fn.confirm = function(message)
        asked[#asked + 1] = message
        return 3
    end

    local chan = open_channel()
    assert(is_open(chan))
    vim.g.neovide_channel_id = chan
    load("exit_handler.lua")(true, true, true)
    local closed = vim.wait(2000, function()
        return not is_open(chan)
    end, 10)

    -- Without attach mode the same handler asks first (and Cancel keeps everything).
    local other = open_channel()
    vim.g.neovide_channel_id = other
    load("exit_handler.lua")(true, true, false)
    vim.cmd, vim.fn.confirm = real_cmd, real_confirm

    assert(closed, "the channel is still open")
    assert(#commands == 0, "the handler ran " .. vim.inspect(commands))
    assert(#asked == 1, "the handler asked " .. vim.inspect(asked))
    assert(is_open(other), "cancelling the question closed the channel")
    assert(vim.v.dying == 0 and vim.v.exiting == vim.NIL, "nvim is on its way out")
end

-- Two UIs on one nvim: `g:neovide_channel_id` names the one that attached last. An attached quit
-- given its own channel closes that one and leaves the other UI's open.
function cases.attached_quit_closes_its_own_channel_not_the_last_attachers()
    local address = vim.v.servername ~= "" and vim.v.servername or vim.fn.serverstart()
    local function is_open(chan)
        return vim.api.nvim_get_chan_info(chan).id ~= nil
    end
    local own = vim.fn.sockconnect("pipe", address, { rpc = true })
    local last = vim.fn.sockconnect("pipe", address, { rpc = true })
    vim.g.neovide_channel_id = last
    load("exit_handler.lua")(true, true, true, own)
    local closed = vim.wait(2000, function()
        return not is_open(own)
    end, 10)
    assert(closed, "the quitting UI's channel is still open")
    assert(is_open(last), "the other UI's channel was closed")
    assert(vim.v.dying == 0 and vim.v.exiting == vim.NIL, "nvim is on its way out")
end

local run = cases[case]
assert(run, "no case " .. tostring(case))
-- A failure is written out here: an error ending a `-l` script is not always printed.
local ok, failure = xpcall(run, debug.traceback)
if not ok then
    io.stderr:write(tostring(failure) .. "\n")
    io.stderr:flush()
    os.exit(1)
end
io.stdout:write("ok\n")
