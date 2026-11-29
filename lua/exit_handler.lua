local function quit(confirm)
    if confirm then
        vim.cmd("confirm qa")
    else
        vim.cmd("qa!")
    end
end

-- `always_confirm` (neovibe): an embedding that must never force-quit nvim asks it instead.
-- `always_detach`: the UI attached to an nvim it did not start, which is not its to quit; leaving
-- closes this UI's channel and the nvim goes on.
local function detach_handler(is_remote, always_confirm, always_detach)
    if always_detach then
        -- The channel this request came over, this UI's own: `g:neovide_channel_id` names whichever Neovide
        -- attached last.
        vim.fn.chanclose(vim.api.nvim_get_chan_info(0).id)
        return
    end
    local confirm = always_confirm or vim.g.neovide_confirm_quit or false
    if is_remote then
        local detach = vim.g.neovide_detach_on_quit or "prompt"
        local c
        if detach == "always_quit" then
            c = 2
        elseif detach == "always_detach" then
            c = 1
        else
            c = vim.fn.confirm("Closing remote connection.", "&Detach\n&Quit\n&Cancel", 1)
        end

        if c == 1 then
            vim.fn.chanclose(vim.g.neovide_channel_id)
        elseif c == 2 then
            quit(confirm)
        end
    else
        quit(confirm)
    end
end
return detach_handler(...)
