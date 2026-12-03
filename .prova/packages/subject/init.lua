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
	-- Where cargo put it, as cargo says: a target dir set by CARGO_TARGET_DIR, a build dir or .cargo/config (Horai's
	-- sweeps, a session's warm dirs) is never <root>/target, and a guessed path spawns nothing.
	local built = shell.run(
		{ "cargo", "build", "-p", "archetect", "--bin", "archetect", "--message-format=json-render-diagnostics" },
		{ cwd = prova.root, timeout = "600s", check = true }
	)
	local exe
	for line in (built.stdout or ""):gmatch("[^\n]+") do
		local ok, msg = pcall(json.decode, line)
		if ok and type(msg) == "table" and msg.reason == "compiler-artifact" and type(msg.executable) == "string"
			and msg.target and msg.target.name == "archetect" then
			exe = msg.executable
		end
	end
	if not exe then
		error("cargo built archetect but named no executable for it in its artifact messages")
	end
	return exe
end)

return M
