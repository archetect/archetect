-- `.archetect/rendered.toml`: a completed render records what produced its tree, in the tree (E m/36863,
-- archetect-core/src/archetype/rendered.rs). The archetype that rendered (a catalog's leaf, with the catalog it was
-- reached through), its declared facts, every answer's key, and the values of only the answers it marks safe.

local workspace = require("prova.workspace")

local bin = require("subject").bin

local ws_fixture = prova.fixture("rendered-fixtures", Scope.File, function(ctx)
	local ws = workspace.create(ctx)
	ws:write("service/archetype.yaml", [[
description: "Service"
requires:
  archetect: "3.0.0"
facts:
  shape: [serves, durable]
  tier: 2
record_answers: [service_name]
]])
	ws:write("service/archetype.lua", [[
local context = Context.new()
context:prompt_text("Service Name:", "service_name", { default = "orders" })
context:prompt_text("Token:", "token")
context:prompt_select("Messaging:", "messaging", { "none", "kafka" }, { default = "none" })
directory.render("contents", context)
]])
	ws:write("service/contents/README.md", "# {{ service_name }}\n")
	ws:write("catalog/archetype.yaml", [[
description: "Catalog"
requires:
  archetect: "3.0.0"
catalog:
  service:
    description: "A service"
    source: "../service"
]])
	ws:write("broken/archetype.yaml", 'description: "Broken"\nrequires:\n  archetect: "3.0.0"\n')
	ws:write("broken/archetype.lua", 'error("this archetype fails")\n')
	return ws
end)

local function render(t, ws, args)
	local cmd = { t:use(bin), "render" }
	for _, a in ipairs(args) do
		table.insert(cmd, a)
	end
	return shell.run(cmd)
end

prova.test("a completed render records its archetype, facts and answer keys, and only the values marked safe", function(t)
	local ws = t:use(ws_fixture)
	local out = render(t, ws, {
		ws:file("service"), "--destination", ws:file("svc"), "--headless", "-D",
		"-a", "token=s3cret-value", "-a", "service_name=billing",
	})
	t:expect(out.code, out.stderr):equals(0)
	local record = ws:read("svc/.archetect/rendered.toml")
	t:expect(record):contains("schema = 1")
	t:expect(record, "the archetype that rendered"):contains(ws:file("service"))
	t:expect(record, "a declared fact"):contains('shape = ["serves", "durable"]')
	t:expect(record):contains("tier = 2")
	t:expect(record, "every key its prompts resolved, the defaulted one too, and no configured answer it never asked")
		:contains('keys = ["messaging", "service_name", "token"]')
	t:expect(record, "a value marked safe"):contains('service_name = "billing"')
	t:expect(record, "a value never marked safe never lands in the tree"):never():contains("s3cret-value")
	t:expect(record, "nor does an unmarked default"):never():contains('messaging = "none"')
end)

prova.test("a render through a catalog records the leaf that rendered and the catalog it came through", function(t)
	local ws = t:use(ws_fixture)
	local out = render(t, ws, {
		ws:file("catalog"), ws:file("via"), "service", "--headless", "-D", "-a", "token=x",
	})
	t:expect(out.code, out.stderr):equals(0)
	local record = ws:read("via/.archetect/rendered.toml")
	t:expect(record, "the leaf's facts, not the catalog's none"):contains('shape = ["serves", "durable"]')
	t:expect(record):contains('catalog_path = "service"')
	t:expect(record, "the catalog it was reached through"):contains("via = [")
	t:expect(record):contains(ws:file("catalog"))
end)

prova.test("a render that fails records nothing", function(t)
	local ws = t:use(ws_fixture)
	local out = render(t, ws, { ws:file("broken"), "--destination", ws:file("failed"), "--headless", "-D" })
	t:expect(out.code):never():equals(0)
	t:expect(fs.exists(ws:file("failed/.archetect/rendered.toml")), "no record of a render that didn't complete"):equals(false)
end)
