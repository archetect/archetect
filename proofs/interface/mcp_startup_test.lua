-- `archetect mcp` answers before it knows the catalog. The catalog index resolves every catalog
-- source, which with a cold cache clones each one; a client waiting on `initialize`, or on a
-- `describe` of a local path, must never wait on that.
--
-- Hermetic: archetect's config, cache and data live in the workspace, and the one catalog it is
-- given names an ssh source whose transport is a script that only stalls. No network is reached.

local workspace = require("prova.workspace")
local bin = require("subject").bin

local STALL_SECS = 60

local function stalled_catalog(ctx)
	local ws = workspace.create(ctx)
	ws:write("archetype/archetype.yaml", 'description: "Local"\nrequires:\n  archetect: "3.0.0"\n')
	ws:write("archetype/archetype.lua", [[
local context = Context.new()
context:prompt_text("Service Name:", "service_name", { default = "orders" })
]])
	ws:write("xdg/config/archetect/archetect.yaml", table.concat({
		"catalog:",
		"  stalled:",
		'    description: "A catalog whose source never answers"',
		'    source: "ssh://git@127.0.0.1:9/never.git"',
		"",
	}, "\n"))
	ws:write("stall.sh", "#!/bin/sh\nsleep " .. STALL_SECS .. "\n")
	shell.run({ "chmod", "+x", ws:file("stall.sh") }, { check = true })
	return ws
end

local function env_for(ws)
	return {
		XDG_CONFIG_HOME = ws:file("xdg/config"),
		XDG_CACHE_HOME = ws:file("xdg/cache"),
		XDG_DATA_HOME = ws:file("xdg/data"),
		GIT_SSH_VARIANT = "ssh",
		GIT_SSH = ws:file("stall.sh"),
	}
end

prova.test("mcp answers initialize and a local describe while its catalog's source stalls", function(t)
	local ws = stalled_catalog(t)
	local reqs = table.concat({
		'{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"proof","version":"0"}}}',
		'{"jsonrpc":"2.0","method":"notifications/initialized"}',
		'{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"describe","arguments":{"source":"'
			.. ws:file("archetype") .. '"}}}',
		"",
	}, "\n")
	local reqfile = ws:write("requests.jsonl", reqs)
	-- A bound well inside the stall: indexing first would hold every answer past it, and the
	-- bound passing is this row's red, said as one.
	local ran, out = pcall(shell.run, { "sh", "-c", t:use(bin) .. " mcp < " .. reqfile }, { timeout = "15s", env = env_for(ws) })
	t:expect(ran, "mcp ended inside the bound: " .. (ran and "" or tostring(out):sub(1, 200))):equals(true)
	local initialized, described
	for line in string.gmatch(ran and out.stdout or "", "[^\n]+") do
		local ok, msg = pcall(json.decode, line)
		if ok and type(msg) == "table" then
			if msg.id == 1 and msg.result then initialized = true end
			if msg.id == 2 and msg.result then described = json.decode(msg.result.content[1].text) end
		end
	end
	t:expect(initialized == true, "initialize answered inside the bound"):equals(true)
	t:expect(described ~= nil, "describe answered inside the bound"):equals(true)
	t:expect(described and described.prompts[1].key):equals("service_name")
end)

prova.test("a catalog ask past its index bound is answered by name while the build goes on", function(t)
	local ws = stalled_catalog(t)
	local reqs = table.concat({
		'{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"proof","version":"0"}}}',
		'{"jsonrpc":"2.0","method":"notifications/initialized"}',
		'{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"catalog_browse","arguments":{}}}',
		"",
	}, "\n")
	local reqfile = ws:write("requests.jsonl", reqs)
	local env = env_for(ws)
	-- The ask's own bound, lowered so the row reads it in seconds; the stall outlasts the whole row.
	env.ARCHETECT_MCP_INDEX_WAIT_MS = "1500"
	-- stdin stays open past the bound (the sleep), as a client's does, so the answer is read
	-- before mcp sees its end.
	local ran, out = pcall(shell.run, { "sh", "-c", "(cat " .. reqfile .. "; sleep 4) | " .. t:use(bin) .. " mcp" },
		{ timeout = "20s", env = env })
	t:expect(ran, "mcp ended inside the bound: " .. (ran and "" or tostring(out):sub(1, 200))):equals(true)
	local browsed
	for line in string.gmatch(ran and out.stdout or "", "[^\n]+") do
		local ok, msg = pcall(json.decode, line)
		if ok and type(msg) == "table" and msg.id == 2 and msg.result then
			browsed = msg.result.content[1].text
		end
	end
	t:expect(browsed ~= nil, "catalog_browse answered inside the bound"):equals(true)
	t:expect(browsed or ""):contains("isn't built within 1500ms")
	t:expect(browsed or "", "the build's own end is said"):contains("git gives a source up at its own bound")
	t:expect(browsed or "", "and what a source given up costs"):contains("stays out of the index until the server restarts")
	t:expect(browsed or ""):contains("ssh://git@127.0.0.1:9/never.git")
end)
