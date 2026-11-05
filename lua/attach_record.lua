-- The record of an nvim this UI attaches to without having started it (attach mode). It runs as the
-- session's first request, before anything else Neovide puts into the nvim, and keeps what the
-- session's setup and `init.lua` are about to change. `_G.__neovide_attach.cleanup(chan)` puts it
-- back, so the nvim goes on as it was before the attach.
--
-- A second attach before a cleanup keeps the first record, which is the nvim as it was before any of
-- them; the earlier attach's variable watchers and leave hook are removed, since the new session adds
-- its own.
---@class AttachOptions
---@field chan integer

---@type AttachOptions
local opts = ...

local OPTIONS = { "lazyredraw", "termguicolors", "title", "titlestring", "background" }
local GROUPS =
    { "Neovide", "NeovideIntroBanner", "NeovideProgressBar", "NeovideDocumentState", "NeovideScrollbar" }
local COMMANDS = {
    "NeovideRegisterRightClick",
    "NeovideUnregisterRightClick",
    "NeovideFocus",
    "NeovideHelp",
    "NeovideForceClick",
    "NeovideConfig",
}

-- How often the record looks at its channel until that channel's UI is up.
local WATCH_MS = 500

local uv = vim.uv or vim.loop

local function group_exists(name)
    return (pcall(vim.api.nvim_get_autocmds, { group = name }))
end

-- `:function!` lists a function so that the listing defines it again; the "Last set from" lines
-- 'verbose' adds are not part of it.
local function watch_global_listing()
    local ok, result = pcall(vim.api.nvim_exec2, "function! WatchGlobal", { output = true })
    if not ok then
        return false
    end
    local lines = {}
    for _, line in ipairs(vim.split(result.output, "\n", { plain = true })) do
        if not line:match("^\tLast set from ") then
            lines[#lines + 1] = line
        end
    end
    return table.concat(lines, "\n")
end

local function variable(name)
    local ok, value = pcall(vim.api.nvim_get_var, name)
    if ok then
        return { present = true, value = value }
    end
    return { present = false }
end

local function restore_variable(name, recorded)
    if recorded.present then
        local ok, now = pcall(vim.api.nvim_get_var, name)
        if not ok or not vim.deep_equal(now, recorded.value) then
            pcall(vim.api.nvim_set_var, name, recorded.value)
        end
    else
        pcall(vim.api.nvim_del_var, name)
    end
end

local function neovide_globals()
    local found = {}
    for _, name in ipairs(vim.api.nvim_eval("keys(g:)")) do
        if name:sub(1, 7) == "neovide" then
            local ok, value = pcall(vim.api.nvim_get_var, name)
            if ok then
                found[name] = value
            end
        end
    end
    return found
end

-- What tells a command apart: its definition as nvim reports it, a callback by its identity.
local function command_print(name)
    local info = vim.api.nvim_get_commands({ builtin = false })[name]
    if not info then
        return nil
    end
    local print = {}
    for key, value in pairs(info) do
        print[key] = type(value) == "function" and tostring(value) or value
    end
    return print
end

local function unwatch(watcher)
    pcall(
        vim.api.nvim_exec2,
        ("call dictwatcherdel(g:, %s, function(%s))"):format(
            vim.fn.string(watcher[1]),
            vim.fn.string(watcher[2])
        ),
        {}
    )
end

local previous = rawget(_G, "__neovide_attach")
local before, made
if type(previous) == "table" and type(previous.before) == "table" and type(previous.made) == "table" then
    before, made = previous.before, previous.made
    for _, watcher in ipairs(made.watchers) do
        unwatch(watcher)
    end
    made.watchers = {}
    if previous.leave then
        pcall(vim.api.nvim_del_autocmd, previous.leave)
    end
    if previous.stop_watch then
        previous.stop_watch()
    end
else
    before = {
        globals = neovide_globals(),
        clipboard = variable("clipboard"),
        loaded_clipboard_provider = variable("loaded_clipboard_provider"),
        options = {},
        groups = {},
        commands = {},
        watch_global = watch_global_listing(),
        neovide = rawget(_G, "neovide"),
    }
    for _, name in ipairs(OPTIONS) do
        before.options[name] = vim.o[name]
    end
    for _, name in ipairs(GROUPS) do
        before.groups[name] = group_exists(name)
    end
    local commands = vim.api.nvim_get_commands({ builtin = false })
    for _, name in ipairs(COMMANDS) do
        before.commands[name] = commands[name] ~= nil
    end
    made = { commands = {}, watchers = {}, options = {}, clipboard = false, watch_global = nil }
end

local attach = { chan = opts.chan, before = before, made = made, torn = false, leave = nil, watch = nil }

-- Stops the look at the channel that runs until its UI is up; nothing when there is none.
function attach.stop_watch()
    local timer = attach.watch
    attach.watch = nil
    if timer and not timer:is_closing() then
        timer:stop()
        timer:close()
    end
end

-- A command of the person's that existed before the attach stays theirs.
function attach.may_define(name)
    return not before.commands[name]
end

function attach.defined(name)
    made.commands[name] = command_print(name)
end

function attach.option_set(name, value)
    made.options[name] = value
end

function attach.watched(name, callback_name)
    if type(callback_name) == "string" and callback_name ~= "" then
        made.watchers[#made.watchers + 1] = { name, callback_name }
    end
end

function attach.clipboard_set()
    made.clipboard = true
end

function attach.watch_global_defined()
    made.watch_global = watch_global_listing()
end

-- Undoes what Neovide put in, for this session's channel only, in this order: the UI's leave hook,
-- its augroups, its commands, its variable watchers, the options it set, its clipboard provider,
-- the `g:neovide*` variables, `WatchGlobal`, `_G.neovide`, and this record last. Something the person changed since
-- (an option set to another value, a command or `WatchGlobal` redefined) is left as it is.
function attach.cleanup(chan)
    if attach.torn or chan ~= attach.chan or rawget(_G, "__neovide_attach") ~= attach then
        return false
    end
    attach.torn = true
    attach.stop_watch()
    pcall(vim.api.nvim_del_autocmd, attach.leave)

    for _, name in ipairs(GROUPS) do
        if not before.groups[name] and group_exists(name) then
            pcall(vim.api.nvim_del_augroup_by_name, name)
        end
    end

    for name, print in pairs(made.commands) do
        if vim.deep_equal(command_print(name), print) then
            pcall(vim.api.nvim_del_user_command, name)
        end
    end

    for _, watcher in ipairs(made.watchers) do
        unwatch(watcher)
    end

    for name, value in pairs(made.options) do
        if vim.deep_equal(vim.o[name], value) and not vim.deep_equal(value, before.options[name]) then
            pcall(vim.api.nvim_set_option_value, name, before.options[name], {})
        end
    end

    if made.clipboard then
        local ok, now = pcall(vim.api.nvim_get_var, "clipboard")
        if ok and type(now) == "table" and now.name == "neovide" then
            restore_variable("clipboard", before.clipboard)
            -- The provider reads `g:clipboard` when it loads, so it loads again with the person's.
            pcall(vim.api.nvim_del_var, "loaded_clipboard_provider")
            pcall(vim.cmd.runtime, "autoload/provider/clipboard.vim")
            restore_variable("loaded_clipboard_provider", before.loaded_clipboard_provider)
        end
    end

    local now = neovide_globals()
    for name in pairs(now) do
        if before.globals[name] == nil then
            pcall(vim.api.nvim_del_var, name)
        end
    end
    for name, value in pairs(before.globals) do
        restore_variable(name, { present = true, value = value })
    end

    if made.watch_global ~= nil and watch_global_listing() == made.watch_global then
        if before.watch_global then
            pcall(vim.api.nvim_exec2, before.watch_global, {})
        else
            pcall(vim.api.nvim_exec2, "delfunction WatchGlobal", {})
        end
    end

    rawset(_G, "neovide", before.neovide)
    rawset(_G, "__neovide_attach", nil)
    return true
end

-- The record goes with this UI's channel however that ends (the host's hang-up, a `:connect` typed
-- in the UI, a lost connection): nvim reports the leave with the UI's channel. When the host's own
-- cleanup came first, there is nothing left for this to do.
attach.leave = vim.api.nvim_create_autocmd("UILeave", {
    desc = "Neovide: undo the attach when its UI leaves",
    callback = function()
        if attach.torn or rawget(_G, "__neovide_attach") ~= attach then
            return
        end
        local event = vim.v.event
        if type(event) == "table" and event.chan == attach.chan then
            -- The cleanup deletes this hook.
            attach.cleanup(attach.chan)
        end
    end,
})

-- Before its UI attaches, nothing reports the channel's end: a launch that ends after this record and before
-- `nvim_ui_attach` (the setup's bound, an editor dropped on the way) would leave the record and whatever the setup
-- had put in. So while that channel has no UI up, a timer looks at it every WATCH_MS and runs the cleanup once the
-- channel is gone; once the UI is up, the leave hook above takes over and the timer stops. A channel that is not
-- open when the record is made gets no timer.
local function chan_open(chan)
    local ok, info = pcall(vim.api.nvim_get_chan_info, chan)
    return ok and type(info) == "table" and info.id ~= nil
end

local function ui_up(chan)
    for _, ui in ipairs(vim.api.nvim_list_uis()) do
        if ui.chan == chan then
            return true
        end
    end
    return false
end

if uv and chan_open(attach.chan) then
    attach.watch = uv.new_timer()
    attach.watch:start(WATCH_MS, WATCH_MS, function()
        vim.schedule(function()
            if attach.torn or rawget(_G, "__neovide_attach") ~= attach then
                attach.stop_watch()
                return
            end
            if ui_up(attach.chan) then
                attach.stop_watch()
            elseif not chan_open(attach.chan) then
                -- The cleanup stops the timer.
                attach.cleanup(attach.chan)
            end
        end)
    end)
end

rawset(_G, "__neovide_attach", attach)
return true
