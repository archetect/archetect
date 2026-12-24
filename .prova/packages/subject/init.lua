--- The system under proof: the archetect binary itself.
---
--- Every suite in this tree drives the SHIPPED CLI, never library internals, so
--- every suite needs the same thing — one build, one path. Declaring it once here
--- rather than copy-pasting a `Scope.File` fixture per file buys two things:
---
---   * `Scope.Run` — the workspace is built at most once per run, not once per
---     proof file that happens to need it.
---   * an override hook — the coverage lane builds an INSTRUMENTED archetect into
---     its own target dir and points the suite at it, which is the only way a
---     black-box suite can contribute to a coverage number at all.
---
--- The override is an env var rather than a switch because the process that sets
--- it is a DIFFERENT prova run: the coverage conduct shells out to a plain
--- `prova`, and a switch cannot cross a process boundary.
local M = {}

M.bin = prova.fixture("archetect-bin", Scope.Run, function(ctx)
	local instrumented = os.getenv("ARCHETECT_SUBJECT_BIN")
	if instrumented and instrumented ~= "" then
		-- Named by the conductor; building over it would discard the
		-- instrumentation that is the whole reason it was named.
		return instrumented
	end
	-- The path comes from the build, never from a guess at its layout: a sweep
	-- may point CARGO_TARGET_DIR (or a config's target-dir) anywhere, and a
	-- binary looked for under `target/debug` is then missing for every suite.
	-- Bounded by progress, not by a wall alone: a cold build on a loaded host
	-- (the Studio at load 37) runs past 10 minutes while still compiling, so it
	-- is cut only after 10 minutes with no output on either stream, inside a
	-- 30 minute ceiling.
	local built = shell.run(
		"cargo build -p archetect --bin archetect --message-format=json-render-diagnostics",
		{ cwd = prova.root, timeout = "1800s", idle_timeout = "600s", check = true }
	)
	for line in built.stdout:gmatch("[^\n]+") do
		if line:find('"executable"', 1, true) then
			local msg = json.decode(line)
			if msg.reason == "compiler-artifact" and msg.target and msg.target.name == "archetect" and msg.executable then
				return msg.executable
			end
		end
	end
	error("cargo build -p archetect named no archetect executable in its output")
end)

return M
