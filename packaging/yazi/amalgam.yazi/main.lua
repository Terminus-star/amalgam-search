--- @since 25.5.31
-- amalgam.yazi: search the current folder with Amalgam Search's index from
-- Yazi (Everything syntax, `fuzzy:` too). Opens fm-fzf limited to the folder
-- Yazi shows, then reveals the chosen file in Yazi. Needs `ams` and `fm-fzf`
-- on PATH; a running Amalgam Search (window or daemon) makes each keystroke
-- instant, otherwise the saved index is read (slower).

local current = ya.sync(function()
	return tostring(cx.active.current.cwd)
end)

local function fail(message)
	ya.notify { title = "Amalgam Search", content = message, timeout = 5, level = "error" }
end

local function entry()
	local folder = current()
	local permit = ui.hide()
	local child, err = Command("fm-fzf")
		:arg({ "--in", folder })
		:stdin(Command.INHERIT)
		:stdout(Command.PIPED)
		:stderr(Command.INHERIT)
		:spawn()
	if not child then
		permit:drop()
		return fail("Cannot start fm-fzf: " .. tostring(err))
	end
	local output, wait_err = child:wait_with_output()
	permit:drop()
	if not output then
		return fail("fm-fzf failed: " .. tostring(wait_err))
	end
	-- fzf exits 130 when cancelled and 1 when nothing was picked.
	if not output.status.success then
		return
	end
	local path = output.stdout:gsub("\n$", "")
	if path ~= "" then
		ya.emit("reveal", { path })
	end
end

return { entry = entry }
