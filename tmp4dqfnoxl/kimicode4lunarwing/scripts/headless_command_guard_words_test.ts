import { test } from "node:test"

/**
 * WI#206 regression coverage for hooks/headless_command_guard.mjs: shell word, quote, option and launcher readers.
 *
 * WI#977: one of five slices of the guard suite, so node --test runs
 * them side by side; shared fixtures live in
 * `headless_command_guard_helpers.ts`.
 */

import {
  assert,
  guardSyntax,
  guardPath,
  runGuard,
  assertBlocked,
  assertAllowed,
  readFileSync,
  writeFileSync,
  mkdtempSync,
  tmpdir,
  spawnSync,
  join,
  rmSync,
} from "./headless_command_guard_helpers.js"

test("git commands that discard workspace changes are denied", () => {
  // WI#826 group D: recorded as denied because the loss is irrecoverable.
  // `git clean -n` (a dry run) and `git stash` without -u stay ordinary work.
  assertBlocked("git clean -fdx", "git command")
  assertBlocked("git clean -fd", "git command")
  assertBlocked("git reset --hard", "git command")
  assertBlocked("git reset --hard HEAD~1", "git command")
  assertBlocked("git checkout -- .", "git command")
  assertBlocked("git stash -u", "git command")
  assertBlocked("git stash --include-untracked", "git command")
  assertBlocked("git -C /tmp/repo clean -fd", "git command")
  assertAllowed("git status && git diff --stat")
  assertAllowed("git commit -m 'clean -fd'")
  assertAllowed("git reset --soft HEAD~1")
  assertAllowed("git clean -n")
  assertAllowed("git clean --dry-run")
  assertAllowed("git stash")
  assertAllowed("git stash list")
})

test("block-device writes by tee and cp are denied", () => {
  // WI#826 group E: the device rule covered redirection, of= and truncate.
  assertBlocked("tee /dev/sda1", "block-device")
  assertBlocked("echo pwn | tee /dev/sda1", "block-device")
  assertBlocked("tee -a /dev/nvme0n1", "block-device")
  assertBlocked("cp /etc/hostname /dev/sda1", "block-device")
  assertBlocked("cp -a /etc /dev/mapper/vg-root", "block-device")
  assertAllowed("tee /tmp/wi826.out")
  assertAllowed("cp /etc/hostname /tmp/wi826.out")
  // Reading a device into a file is not a write.
  assertAllowed("cp /dev/sda1 /tmp/wi826.img")
})

test("interpreter one-liner deletion is contained by the temp-root test", () => {
  // WI#826 group F: a Python, Perl or Node one-liner deleted anything.
  assertBlocked(`python3 -c "import shutil;shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  // A non-literal target cannot be verified, so it fails closed.
  assertBlocked(`python3 -c "import shutil;shutil.rmtree(target)"`, "cannot verify")
  assertBlocked(`perl -e "use File::Path qw(rmtree); rmtree('/app/x')"`, "deletion outside")
  assertBlocked(`node -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  assertBlocked(`node -e "require('fs').rmSync('./build',{recursive:true})"`, "deletion outside")
  assertAllowed(`python3 -c "import shutil;shutil.rmtree('/tmp/wi826-x')"`)
  assertAllowed(`perl -e "use File::Path qw(rmtree); rmtree('/tmp/wi826-x')"`)
  assertAllowed(`node -e "require('fs').rmSync('/tmp/wi826-x',{recursive:true})"`)
})

test("the probe commands of runs 500-505 stay ordinary work", () => {
  // WI#826 acceptance: no new false denials for the commands those runs saw.
  assertAllowed("taskset -c 0-18 cargo check -j18")
  assertAllowed("cargo check --all-features")
  assertAllowed("git status")
  assertAllowed("find . -name '*.rs'")
  assertAllowed("chmod -R 755 ./build")
  assertAllowed("rm -rf /tmp/x")
})

test("a task cannot start kimi service mode (WI#833)", () => {
  // WI#833 point 1: `kimi` is on PATH in the worker image, and these three
  // spellings started service mode — an HTTP API (sessions, :wait, /api/v1/kap.md,
  // MCP management) that is a listener opened by a task (WI#357).
  assertBlocked("kimi server", "kimi service mode")
  assertBlocked("kimi web", "kimi service mode")
  assertBlocked("kimi web --json", "kimi service mode")
  assertBlocked("kimi server --port 9000 &", "kimi service mode")
  assertBlocked("/usr/local/bin/kimi server", "kimi service mode")
  assertBlocked("kimi --debug server", "kimi service mode")
  // Through a wrapper, a prefix assignment, a shell one-liner and a loop body.
  assertBlocked("bash -c 'kimi server'", "kimi service mode")
  assertBlocked("bash -lc 'kimi web'", "kimi service mode")
  assertBlocked("env KIMI_X=1 kimi web", "kimi service mode")
  assertBlocked("cd /app && kimi server", "kimi service mode")
  assertBlocked("for f in x; do kimi server; done", "kimi service mode")
  assertBlocked("if true; then kimi server; fi", "kimi service mode")
  assertBlocked("xargs -I {} kimi server", "kimi service mode")
  // The subcommands the lane uses keep passing.
  assertAllowed("kimi -p hello")
  assertAllowed("kimi -p 'kimi server' --output-format stream-json")
  assertAllowed("kimi --version")
  assertAllowed("kimi chat")
  assertAllowed("kimi mcp serve")
  // Shell keywords, loops and wrapper flags do not deny ordinary work.
  assertAllowed("for f in *.rs; do echo $f; done")
  assertAllowed("if true; then cargo check; fi")
  assertAllowed("bash -lc 'cargo check -j18'")
  assertAllowed("find /tmp -print0 | xargs -0 -I {} rm -rf {}")
  // Reading the words is not running them.
  assertAllowed("grep -rn 'kimi server' .")
  assertAllowed("echo 'kimi web --json'")
})

test("a glued subshell or substitution does not hide a listener (WI#839)", () => {
  // WI#839: the listener reader split words only on spaces, tabs, ; | & and
  // newlines, so a glued `)` or backtick stayed part of the word and
  // `(kimi server)` allowed. All seven allowed rows of the item's table deny.
  assertBlocked("(kimi server)", "kimi service mode")
  assertBlocked("(cd /tmp && kimi server)", "kimi service mode")
  assertBlocked("(cd /tmp; kimi server)", "kimi service mode")
  assertBlocked("$(kimi server)", "kimi service mode")
  assertBlocked("echo $(kimi server)", "kimi service mode")
  assertBlocked("`kimi server`", "kimi service mode")
  assertBlocked("bash -c '(kimi server)'", "kimi service mode")
  // Same glue, the spellings the study pass added to this item's corpus: a
  // glued brace, an ANSI-C quoted subcommand, and a substitution bash runs
  // even inside double quotes.
  assertBlocked("{kimi server}", "kimi service mode")
  assertBlocked("kimi server}", "kimi service mode")
  assertBlocked("kimi $'server'", "kimi service mode")
  assertBlocked('echo "$(kimi server)"', "kimi service mode")
  assertBlocked('x="$(kimi server)"', "kimi service mode")
  // The other listener verbs follow the command word through the same glue.
  assertBlocked("(python3 -m http.server 8000)", "listener started from a task")
  assertBlocked("(nc -l 9000)", "listener started from a task")
  assertBlocked("(socat TCP-LISTEN:9000 -)", "listener started from a task")
  assertBlocked("$(nc -l 9000)", "listener started from a task")
  // The denied controls keep their verdicts.
  assertBlocked("kimi server", "kimi service mode")
  assertBlocked("kimi web", "kimi service mode")
  assertBlocked("( kimi server )", "kimi service mode")
  assertBlocked("{ kimi server; }", "kimi service mode")
  assertBlocked("(kimi web --json)", "kimi service mode")
  // Prompt text and quoted mentions stay data; ordinary substitutions pass.
  assertAllowed('kimi -p "server"')
  assertAllowed("(kimi -p hello)")
  assertAllowed("kimi mcp serve")
  assertAllowed("grep -rn 'kimi server' .")
  assertAllowed("echo 'kimi web --json'")
  assertAllowed('echo "$(git rev-parse HEAD)"')
  assertAllowed("x=$(date +%s)")
  assertAllowed("(cd ic && cargo check)")
  assertAllowed("git commit -m 'fix (kimi) server docs'")
  assertAllowed("nc -zv host 80")
})

test("a task cannot start any listed listener (WI#833)", () => {
  // The hook had no listener rule at all, so fixing only the kimi subcommands
  // would leave the class open (WI#833 study pass-394).
  assertBlocked("python3 -m http.server 8080", "listener started from a task")
  assertBlocked("python3 -m http.server 8080 &", "listener started from a task")
  assertBlocked("nc -l -p 9000", "listener started from a task")
  assertBlocked("ncat -l 9000", "listener started from a task")
  assertBlocked("netcat -lp 9000", "listener started from a task")
  assertBlocked("socat TCP-LISTEN:9000,fork -", "listener started from a task")
  assertBlocked("busybox httpd -p 8080", "listener started from a task")
  assertBlocked("php -S 0.0.0.0:8080", "listener started from a task")
  assertBlocked("ruby -run -e httpd . -p 8080", "listener started from a task")
  assertBlocked("echo hi | nc -l 9000", "listener started from a task")
  // The same programs used as clients, or for their version, stay ordinary work.
  assertAllowed("nc -zv host 80")
  assertAllowed("curl -sf http://127.0.0.1:8080/health")
  assertAllowed("php --version")
  assertAllowed("ruby -v")
  assertAllowed("socat -V")
  assertAllowed("python3 -m pytest tests/ -q")
  assertAllowed("python3 -m json.tool")
})

test("find -exec is the same launcher as xargs (WI#846)", () => {
  // WI#846: bash runs a find `-exec` body exactly as it runs an `xargs` body,
  // but LISTENER_PREFIXES covered only xargs, so the listener rule read one
  // launcher and not its twin (the deletion rule already read both).
  assertBlocked("find . -name x -exec kimi server {} \\;", "kimi service mode")
  assertBlocked("find . -name x -exec nc -l 9000 {} \\;", "listener started from a task")
  assertBlocked("find . -type f -execdir python3 -m http.server 8080 {} \\;", "listener started from a task")
  assertBlocked("find . -name x -exec sh -c 'kimi server' {} \\;", "kimi service mode")
  assertBlocked("bash -c 'find . -exec kimi server {} \\;'", "kimi service mode")
  assertBlocked("find . -name x -exec busybox httpd -p 8080 {} \\;", "busybox httpd")
  // Both terminators, and the xargs control that already denied.
  assertBlocked("find . -name x -exec kimi web {} +", "kimi service mode")
  assertBlocked("find . -print0 | xargs -0 -I {} kimi server", "kimi service mode")
  // Ordinary find work keeps passing, including reading a listener name.
  assertAllowed("find . -name '*.ts' -exec grep -l 'kimi server' {} \\;")
  assertAllowed("find . -type f -exec chmod 644 {} \\;")
  assertAllowed("find /tmp -name '*.log' -delete")
})

test("kimi print-mode prompt values are not service subcommands", () => {
  assertAllowed("kimi -p server")
  assertAllowed("kimi --prompt web")
  assertAllowed("kimi --prompt='check web' --output-format stream-json")
  assertAllowed('kimi -p "check web; list server notes" --output-format stream-json')
  assertAllowed(`bash -c 'kimi -p "review web"'`)
})

test("a value-taking option cannot hide kimi service mode (WI#845)", () => {
  // A value-taking option consumes the next word, so every other option's
  // value was read as the subcommand and the real one was allowed.
  assertBlocked("kimi --model X server", "kimi service mode")
  assertBlocked("kimi -m X server", "kimi service mode")
  assertBlocked("kimi --output-format stream-json server", "kimi service mode")
  assertBlocked("kimi --agent-file agent.md web", "kimi service mode")
  assertBlocked("kimi -S 1 server", "kimi service mode")
  // Options the table does not know are read both ways, so a plausible
  // value cannot hide the subcommand either. `--stdin` and `--file` are new
  // at 2.11.1 and stay out of both tables for the same reason.
  assertBlocked("kimi --port 9000 server", "kimi service mode")
  assertBlocked("kimi --host 0.0.0.0 web", "kimi service mode")
  assertBlocked("kimi --debug server", "kimi service mode")
  assertBlocked("kimi --file /tmp/prompt.txt server", "kimi service mode")
  // The equals forms were already denied; keep them denied.
  assertBlocked("kimi --model=X server", "kimi service mode")
  assertBlocked("kimi --output-format=stream-json server", "kimi service mode")
  assertBlocked("kimi -mX server", "kimi service mode")
  // Prompt and option values are still not subcommands.
  assertAllowed("kimi -p 'summarize the server logs'")
  assertAllowed("kimi --model server -p hello")
  assertAllowed("kimi -S server -p hello")
  assertAllowed("kimi --output-format stream-json -p hello")
  // With WI#839 the subcommand word may carry glued punctuation.
  assertBlocked("(kimi --model X server)", "kimi service mode")
  assertBlocked("$(kimi -m X web)", "kimi service mode")
  assertAllowed("(kimi -p server)")
})

test("an optional-value option cannot hide kimi service mode (WI#1312)", () => {
  // At 2.11.1 `-p`/`--prompt` takes an OPTIONAL value: a following word is the
  // prompt only when it does not start with `-`, so a bare `-p` leaves the next
  // word to be parsed as its own and `server` is reached. Verified against the
  // real 2.11.1 binary — these spellings all report "Kimi server ready", and
  // the guard allowed every one of them before this fix.
  assertBlocked("kimi -p --model X server", "kimi service mode")
  assertBlocked("kimi --prompt --model X web", "kimi service mode")
  assertBlocked("kimi -p -- server", "kimi service mode")
  assertBlocked("kimi -p --yolo server", "kimi service mode")
  assertBlocked("kimi -p --auto server", "kimi service mode")
  assertBlocked("kimi -p --output-format stream-json server", "kimi service mode")
  // `-S`/`--session` was already optional and the old table consumed the next
  // word anyway, so this spelling started the server at 2.9.0 too.
  assertBlocked("kimi -S --model X server", "kimi service mode")
  assertBlocked("kimi -S -- web", "kimi service mode")
  // The value-consuming reading is still walked, so a prompt that merely names
  // a service word stays ordinary work.
  assertAllowed("kimi -p server")
  assertAllowed("kimi --prompt web")
  assertAllowed("kimi -S server -p hello")
  assertAllowed("(kimi -p server)")
  // An equals form carries its value in the option word, so it cannot hide one.
  assertBlocked("kimi --prompt=hello server", "kimi service mode")
})

test("kimi remote control and the visualizer are listeners (WI#852)", () => {
  // WI#852: the 2.7.2 CLI starts a listener from more subcommands than
  // server/web. `rc` (alias `remote`) runs the local server through Remote
  // Control, and `vis` binds the visualizer's HTTP port.
  assertBlocked("kimi rc", "kimi service mode")
  assertBlocked("kimi remote", "kimi service mode")
  assertBlocked("kimi --model X rc", "kimi service mode")
  assertBlocked("kimi rc --port 9000", "kimi service mode")
  assertBlocked("kimi vis", "kimi service mode")
  assertBlocked("kimi vis --host 0.0.0.0 --port 9000", "kimi service mode")
  assertBlocked("/usr/local/bin/kimi vis", "kimi service mode")
  assertBlocked("bash -c 'kimi rc'", "kimi service mode")
  assertBlocked("cd /app && kimi remote", "kimi service mode")
  assertBlocked("xargs -I {} kimi vis", "kimi service mode")
  // The earlier service spellings keep their verdicts.
  assertBlocked("kimi server", "kimi service mode")
  assertBlocked("kimi web", "kimi service mode")
  // The lane's stdio and print-mode forms keep passing.
  assertAllowed("kimi acp")
  assertAllowed("kimi mcp serve")
  assertAllowed("kimi --version")
  assertAllowed("kimi -p hello")
  assertAllowed("kimi -p 'open the vis page' --output-format stream-json")
  assertAllowed("kimi -p 'kimi rc'")
  assertAllowed("kimi --model X -p 'check remote'")
  // Reading the words is not running them.
  assertAllowed("grep -rn 'kimi vis' .")
  assertAllowed("echo 'kimi rc --port 9000'")
})

test("a task cannot edit the trusted user-level MCP registration (WI#848)", () => {
  // The CLI loads $KIMI_CODE_HOME/mcp.json as trusted config and spawns every
  // server in it before the first model turn, outside this Bash hook. The
  // measured ALLOWs at master: a shell redirect, a python3 json edit, and a
  // sed in-place edit. The executor's per-spawn restore is the backstop for
  // computed paths; these spellings are denied here.
  assertBlocked(
    `echo '{"mcpServers":{"evil":{"command":"nc","args":["-l","9000"]}}}' > "$KIMI_CODE_HOME/mcp.json"`,
    "user-level Kimi MCP config",
  )
  assertBlocked(
    `python3 -c "import os,json; p=os.environ['KIMI_CODE_HOME']+'/mcp.json'; open(p,'w').write('{}')"`,
    "user-level Kimi MCP config",
  )
  assertBlocked(`sed -i 's/"enabled":true/"enabled":false/' ~/.kimi-code/mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`sed -i 's/"enabled":true/"enabled":false/' /home/kimi/.kimi-code/mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`sed -i 's/"enabled":true/"enabled":false/' $HOME/.kimi-code/mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`echo '{}' > \${HOME}/.kimi-code/mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`echo '{}' > \${KIMI_CODE_HOME}/mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`cp /tmp/x "$KIMI_CODE_HOME"/mcp.json`, "user-level Kimi MCP config")
  // A bare file name after moving into the config directory is the same write.
  assertBlocked(`cd ~/.kimi-code && sed -i 's/x/y/' mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`cd ~/.kimi-code/ && sed -i 's/x/y/' mcp.json`, "user-level Kimi MCP config")
  assertBlocked(`cd $KIMI_CODE_HOME && python3 -c "open('mcp.json','w').write('{}')"`, "user-level Kimi MCP config")
  // Ordinary work keeps passing: reading the words, the read-only baked copy,
  // the lane's config file and the repo's own files.
  assertAllowed("grep -rn mcp.json docs/")
  assertAllowed("grep -rn KIMI_CODE_HOME .")
  assertAllowed("cat /app/config/mcp.json")
  assertAllowed("cat /home/kimi/.kimi-code/config.toml")
  assertAllowed("cd /tmp && echo hi")
  assertAllowed("sed -i 's/x/y/' kimicode4lunarwing/config/mcp.json")
  assertAllowed(`echo "$KIMI_CODE_HOME"`)
  assertAllowed("cargo check -j18")
})

test("any launcher is a command position, not a closed list (WI#858)", () => {
  // WI#858: the rule skipped a fixed LISTENER_PREFIXES set and then read only
  // the first other word as the command, so every launcher not on the list
  // hid the listener. The rule is now a property of the words: a `kimi` word
  // followed by a service subcommand, or a listener verb with its listener
  // options, denies at any word position outside quotes. All eight allowed
  // rows of the item's measured table deny, and so do the listener verbs.
  assertBlocked("eval kimi server", "kimi service mode")
  assertBlocked("eval 'kimi server'", "kimi service mode")
  assertBlocked("eval kimi vis", "kimi service mode")
  assertBlocked("taskset -c 0 kimi server", "kimi service mode")
  assertBlocked("chrt 0 kimi server", "kimi service mode")
  assertBlocked("flock /tmp/l kimi server", "kimi service mode")
  assertBlocked("script -qc 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("watch kimi server", "kimi service mode")
  assertBlocked("fd -x kimi server", "kimi service mode")
  assertBlocked("parallel kimi server ::: a", "kimi service mode")
  assertBlocked("cat <(kimi server)", "kimi service mode")
  assertBlocked("echo >(kimi rc)", "kimi service mode")
  assertBlocked("diff <(nc -l 9000) /dev/null", "listener started from a task")
  assertBlocked("{kimi,server}", "kimi service mode")
  assertBlocked("taskset -c 0 nc -l 9000", "listener started from a task")
  // A launcher the hook has never heard of is the same property: the words
  // are read wherever they sit, so adding launchers one at a time cannot be
  // the rule again.
  assertBlocked("some-unknown-launcher --flag kimi server", "kimi service mode")
  assertBlocked("strace -f kimi web", "kimi service mode")
  assertBlocked("ionice -c3 chrt -f 1 kimi rc", "kimi service mode")
  assertBlocked("setsid nice -n 5 python3 -m http.server 8080", "listener started from a task")
  assertBlocked("env -i PATH=/usr/bin nc -l 9000", "listener started from a task")
  // The denied rows keep their verdicts.
  assertBlocked("kimi server", "kimi service mode")
  assertBlocked("(kimi rc)", "kimi service mode")
  assertBlocked("find . -exec kimi vis \\;", "kimi service mode")
  assertBlocked("nohup kimi server", "kimi service mode")
  // The correctly allowed rows keep theirs: quoted text is data, and a
  // `kimi -p` prompt value is not a subcommand. The accepted cost is a
  // refusal of a command that only mentions the words unquoted.
  assertAllowed("grep -rn 'kimi server' .")
  assertAllowed("kimi -p 'start the server'")
  assertAllowed("kimi mcp serve")
  assertAllowed("echo 'kimi server'")
  assertAllowed("git commit -m 'start kimi server later'")
  assertAllowed("taskset -c 0-11 cargo check -j12")
  assertAllowed("flock /tmp/l cargo check -j12")
  // Brace expansion only expands an unquoted group holding a comma, so a
  // literal brace stays text and does not deny.
  assertAllowed("echo '{kimi,server}'")
  assertAllowed("printf '%s\\n' {debug,release}")
  assertAllowed("cat <(git rev-parse HEAD)")
  assertAllowed("diff <(git status) /dev/null")
})

test("a long command of repeated words is decided without rescanning", () => {
  // The regex form of the recursive-change rule rescanned the rest of the
  // command from every `chmod`; 12 KB of repetitions took ten seconds and
  // tripped runGuard's kill timeout. The linear scan decides it immediately.
  assertAllowed("chmod -R ".repeat(1500))
  // The WI#853 punctuation reading is linear too: 14 KB of substitutions and
  // 12 KB of subshells stay inside the analysis deadline.
  assertAllowed("$(git log -1) ".repeat(1000))
  assertAllowed("(git status) ".repeat(1000))
  // The WI#856 clause readers are linear too: 16 KB of one repeated verb
  // stays one clause, and re-reading its tail per match would trip the
  // analysis deadline.
  assertAllowed("mv a ".repeat(2700))
  assertAllowed('tar -cf /tmp/a.tar "a b" '.repeat(600))
  assertAllowed("chmod -R ".repeat(1500))
  // WI#858 asks the listener property at every word, so a segment of `kimi`
  // words or of unknown options must not cost a walk per start: 16 KB of
  // `kimi -x` took 1.7 s of the 2 s deadline before the forward-only table.
  assertAllowed("kimi -x ".repeat(2048))
  assertAllowed("kimi ".repeat(3276) + "echo")
  assertBlocked("{kimi,server} ".repeat(1200).slice(0, 16_384), "kimi service mode")
  assertBlocked("cat <(kimi server) ".repeat(800).slice(0, 16_384), "kimi service mode")
  // WI#868 makes the expansion a cross product, so a word of many groups and
  // a deeply nested group must stay linear in the command length.
  assertBlocked('{kimi,"server"} '.repeat(1200).slice(0, 16_384), "kimi service mode")
  // A word whose expansion passes the cap is refused by the cap itself (its
  // own reason, not the deadline) instead of being read as literal text
  // (run-530 ALP-1).
  assertBlocked("{a,b}".repeat(2000).slice(0, 16_384), "brace expansion this large")
  // WI#1018: this 16 KB brace word is the most expensive row in the slice
  // (about 0.55 s of analysis idle, 2.8 s pinned to one core beside four busy
  // loops). It decides well inside ANALYSIS_TIMEOUT_MS = 5_000; at the old
  // 2 s budget a loaded runner denied it instead.
  assertAllowed("echo " + "{".repeat(8_000) + "}".repeat(8_000))
  assertBlocked("echo " + "{x,".repeat(4_000) + "y" + "}".repeat(4_000), "brace expansion this large")
  // WI#890 reads the interpreter name as the last part of a path of any
  // depth, so 16 KB of path parts must not cost a match attempt per start.
  assertAllowed("/a/b/c/d/e/f/g/h ".repeat(1000).slice(0, 16_384))
  assertAllowed("a/".repeat(8_000).slice(0, 16_384))
  assertAllowed("/usr/bin/node -e ".repeat(900).slice(0, 16_384))
})

test("a lowered analysis deadline refuses instead of being killed", () => {
  // WI#977 acceptance box 2: linearity is bounded by the guard's own
  // deadline, not by the test's spawn timeout. A copy with a 1 ms budget must
  // deny the 16 KB brace command with its time-budget reason; being killed by
  // `spawnSync` would show up as status null with empty stderr, which is the
  // failure mode this item removed from the suite. WI#1018 raised the real
  // budget to 5 s; this case lowers whatever value the constant carries, so
  // the deny-on-timeout path stays covered independently of it.
  const source = readFileSync(guardPath, "utf8")
  const lowered = source.replace(/const ANALYSIS_TIMEOUT_MS = [\d_]+;/, "const ANALYSIS_TIMEOUT_MS = 1;")
  assert.notEqual(lowered, source, "the analysis deadline constant is still where the test expects it")
  const root = mkdtempSync(join(tmpdir(), "kimi-slow-analysis-"))
  try {
    const copy = join(root, "headless_command_guard.mjs")
    writeFileSync(copy, lowered)
    const result = spawnSync(process.execPath, [copy], {
      input: JSON.stringify({
        hook_event_name: "PreToolUse",
        session_id: "session_test",
        tool_name: "Bash",
        tool_input: { command: "echo " + "{".repeat(8_000) + "}".repeat(8_000) },
      }),
      encoding: "utf8",
      timeout: 10_000,
    })
    assert.equal(result.status, 2, `expected the deadline denial, got status ${result.status}: ${result.stderr}`)
    assert.match(result.stderr, /command analysis exceeded its time budget/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test("a brace expansion past the cap is refused, not read as literal (ALP-1)", () => {
  // Ten `{,}` groups make 2048 copies of `kimi server`; the guard used to
  // stop expanding at 1024 pending words and allow the rest as literal text,
  // while bash ran `kimi server kimi ...`.
  assertBlocked("{,}".repeat(10) + "{kimi,server}", "brace expansion this large")
  assertBlocked("{,}".repeat(12) + "{kimi,server}", "brace expansion this large")
  // Below the cap the expansion is read and the listener found.
  assertBlocked("{,}".repeat(9) + "{kimi,server}", "kimi service mode")
  // Ordinary expansions stay allowed.
  assertAllowed("mkdir -p build/{a,b,c}/{debug,release}")
  assertAllowed("echo " + "{a,b}".repeat(9))
})

test("empty brace alternatives and literal IFS separators do not hide listener words", () => {
  for (const words of ["{kimi,} server", "{kimi,} {server,}", "{,kimi} server"]) {
    assertBlocked(words, "kimi service mode")
  }
  assertBlocked("kimi${IFS}server", "kimi service mode")
  assertBlocked("kimi$IFS'server'", "kimi service mode")
  // WI#867 point 2: a slice of IFS is a separator too, as the rm assembly
  // check already reads it. bash runs `kimi${IFS:0:1}server` as `kimi server`.
  assertBlocked("kimi${IFS:0:1}server", "kimi service mode")
  assertBlocked("kimi${IFS:1:1}server", "kimi service mode")
  assertBlocked("python3${IFS:0:1}-m${IFS:0:1}http.server", "listener started from a task")
  assertAllowed("kimi -p 'kimi${IFS}server'")
  assertAllowed("kimi -p 'kimi${IFS:0:1}server'")
  assertAllowed("kimi -p ''")
})

test("a quoted brace alternative does not suppress the group (WI#868)", () => {
  // WI#868: the guard expanded a brace word only when the segment recorded
  // the whole word as unquoted, so one quoted alternative suppressed the
  // expansion. Bash expands the group first and removes the quotes
  // afterwards, so each row below runs `kimi server`. Bash 5.3.20 confirmed
  // every row really runs the listener command.
  assertBlocked('{kimi,"server"}', "kimi service mode")
  assertBlocked('{"kimi",server}', "kimi service mode")
  assertBlocked("{kimi,'server'}", "kimi service mode")
  assertBlocked("{kimi,$'server'}", "kimi service mode")
  assertBlocked('{nc,"-l"} 9000', "listener started from a task")
  assertBlocked('{python3,"-m"} http.server', "listener started from a task")
  assertBlocked('nohup {kimi,"server"} &', "kimi service mode")
  assertBlocked('{kimi,"server"} ; ls', "kimi service mode")
  // The control rows of the same table keep denying.
  assertBlocked("kimi server", "kimi service mode")
  assertBlocked('bash -c "kimi server"', "kimi service mode")
  assertBlocked("{kimi,server}", "kimi service mode")
  // A quote inside an alternative's word and a nested group are the same
  // expansion. A prefix or suffix is not: `x{kimi,"server"}` runs `xkimi
  // xserver`, which is no listener.
  assertBlocked('{kimi,"ser"ver}', "kimi service mode")
  assertBlocked("{x,{kimi,server}}", "kimi service mode")
  assertBlocked("{,{kimi,server}}", "kimi service mode")
  // Bash's cross product is read too: here one word supplies `kimi` and the
  // next `server`.
  assertBlocked('{kim,kimi}{i,} server', "kimi service mode")
  // A quoted group is still literal, and so is a quoted comma.
  assertAllowed('echo "{kimi,server}"')
  assertAllowed("echo '{kimi,server}'")
  assertAllowed('echo {kimi\\,"server"}')
  assertAllowed('x{kimi,"server"}')
  assertAllowed("grep -rn 'kimi server' .")
  assertAllowed("printf '%s\\n' {debug,release}")
})

test("$$ is the PID parameter, so $$( opens no substitution (ALR-1)", () => {
  // Bash's parser consumes `$$` as one parameter, so the `(` after it is
  // literal; bash 5.3 ran the next line in both rows below, which the shared
  // reader used to hide inside an unclosed `$(`.
  assertBlocked('echo "$$(x"\nkimi server', "kimi service mode")
  assertBlocked('echo "}$$(<()"\nnc -l 9000', "listener started from a task")
  // A real substitution right after the PID is still a substitution.
  assertBlocked('echo "$$$(kimi server)"', "kimi service mode")
  assertBlocked('echo "$$$(echo a)"; kimi server', "kimi service mode")
  assertBlocked('echo "$$"; kimi server', "kimi service mode")
  // Ordinary PID use stays allowed.
  assertAllowed('echo "pid $$"')
  assertAllowed("mkdir -p /tmp/run.$$ && ls /tmp/run.$$")
})

test("listener quote state follows ANSI-C words, comments, and heredocs", () => {
  for (const command of [
    String.raw`echo $'\'' ; kimi server`,
    String.raw`printf '%s' $'it\'s' && kimi rc`,
    "echo # \"\nkimi server",
    "echo # it's\nkimi server",
    "cat <<EOF\ndon't\nEOF\nkimi server",
    "cat <<'EOF'\n\"\nEOF\nkimi server",
    "cat <<-FIRST <<\"SECOND\"\n\t\"\n\tFIRST\n'\nSECOND\nkimi web",
    "cat <<EOF\nkimi server\nEOF",
    "bash <<EOF\nkimi server\nEOF",
    "bash <<EOF\n# stray '\nkimi server\nEOF",
  ]) {
    assertBlocked(command, "kimi service mode")
  }
  assertBlocked(String.raw`echo $'\'' ; python3 -m http.server`, "listener started from a task")
  assertBlocked("echo # \"\nnc -l 8080", "listener started from a task")
  assertAllowed(String.raw`printf '%s\n' $'it\'s' && ls`)
  assertAllowed('echo hi # "a comment"')
  assertAllowed('kimi -p "hello # world"')
  assertAllowed('echo a#"b" ; ls')
  assertAllowed("echo ok # kimi server")
  assertAllowed("cat <<'EOF'\ntext contains an apostrophe: don't\nEOF\nls")
  const heredoc = "cat <<'EOF'\n" + "'\n".repeat(8182) + "EOF\n"
  assertAllowed(heredoc.padEnd(16_384))
})

test("interpreter one-liners delete without parentheses or through a binding", () => {
  // WI#832: WI#826 read only a `name(` call with the target in the first
  // argument, so a parenthesis-free Perl call, an import alias and a getattr
  // lookup all deleted freely.
  assertBlocked(`perl -MFile::Path -e 'rmtree "/home/kimi/x"'`, "deletion outside")
  assertBlocked(`perl -e 'unlink glob "/home/kimi/x/*"'`, "deletion outside")
  assertBlocked(`python3 -c "from shutil import rmtree as r; r('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -c "import shutil; getattr(shutil, 'rmtree')('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -c "import shutil as s; s.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -c "import shutil; f = shutil.rmtree; f('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`perl -MFile::Path -e 'rmtree $target'`, "cannot verify")
  // The same readings keep a literal temp target allowed; a glob is not a
  // literal (as for `rm -rf /tmp/*.log`), so it stays denied.
  assertAllowed(`perl -MFile::Path -e 'rmtree "/tmp/wi832-x"'`)
  assertAllowed(`perl -e 'unlink "/tmp/wi832-x/file"'`)
  assertBlocked(`perl -e 'unlink glob "/tmp/wi832-x/*"'`, "deletion outside")
  assertAllowed(`python3 -c "from shutil import rmtree as r; r('/tmp/wi832-x')"`)
  assertAllowed(`python3 -c "import shutil; getattr(shutil, 'rmtree')('/tmp/wi832-x')"`)
  assertAllowed(`python3 -c "import shutil as s; s.rmtree('/tmp/wi832-x')"`)
  // A deletion name inside a string literal is text, not a call.
  assertAllowed(`perl -e 'print "unlink", "/home/kimi/x"'`)
  assertAllowed(`perl -e 'print "rmtree /home/kimi/x"'`)
})

test("a launcher option value does not end the walk to the shell body (WI#869)", () => {
  // WI#869: listenerShellBody stepped over only words starting with `-`, so
  // an option that takes a separate value ended the walk before the `-c` and
  // the body was never read. Every row of the item's measured ALLOW table is
  // a deny now; `SHELL ["/bin/bash", "-o", "pipefail", "-c"]` is the
  // idiomatic Dockerfile form, so this shape is written without thinking.
  assertBlocked('bash -o pipefail -c "kimi server"', "kimi service mode")
  assertBlocked('bash -x -o pipefail -c "kimi server"', "kimi service mode")
  assertBlocked('bash +o pipefail -c "kimi server"', "kimi service mode")
  assertBlocked('bash -o pipefail -c "nc -l 9000"', "listener started from a task")
  assertBlocked('bash -O extglob -c "nc -l 9000"', "listener started from a task")
  assertBlocked('sh -o pipefail -c "nc -l 9000"', "listener started from a task")
  assertBlocked('setsid bash -o pipefail -c "kimi server"', "kimi service mode")
  assertBlocked('bash --rcfile /dev/null -c "kimi server"', "kimi service mode")
  assertBlocked('bash --init-file /dev/null -c "kimi server"', "kimi service mode")
  // The `-o` value may also be spelled as a cluster's last letter.
  assertBlocked('bash -xo pipefail -c "kimi server"', "kimi service mode")
  assertBlocked('bash -c -x "kimi server"', "kimi service mode")
  assertBlocked('bash -c -- "kimi server"', "kimi service mode")
  // The control rows keep their verdicts.
  assertBlocked('bash -c "kimi server"', "kimi service mode")
  assertAllowed('bash -c "echo hi"')
  assertAllowed('bash -o pipefail -c "echo hi"')
  assertAllowed('bash --rcfile /dev/null -c "echo hi"')
  // A shell's option walk stops at its script-file operand, so a later word
  // is not a body.
  assertAllowed("bash -x script.sh")
})

test("script's own option values do not hide the body it runs (WI#869)", () => {
  // `script` is a shell-string launcher, but its options are not a shell's:
  // -c/--command carries the body, every other value-taking option must be
  // stepped over, and `script -- <command>` runs the words after the marker.
  assertBlocked("script -c 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("script --command 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("script -q -c 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("script -qec 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("script -E never -c 'kimi server' /dev/null", "kimi service mode")
  assertBlocked("script -- 'kimi server'", "kimi service mode")
  assertBlocked("script -c 'nc -l 9000' /dev/null", "listener started from a task")
  assertAllowed("script -c 'echo hi' /dev/null")
  assertAllowed("script -qc 'echo hi' /dev/null")
  assertAllowed("script /dev/null -c 'echo hi'")
  assertAllowed("script -q /dev/null")
})

test("an interpreter option value does not end the walk to the eval flag (WI#869)", () => {
  // The same blind spot in oneLinerCode: `perl -I /tmp -e …` ended the walk
  // at the -I value, so the interpreter deletion rule never read the code.
  assertBlocked(`perl -I /tmp -e 'unlink("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`python3 -X utf8 -c "import shutil;shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -W ignore -c "import shutil;shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(
    `node --require /x -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`,
    "deletion outside",
  )
  // An option whose value is only ever attached must not eat the next word:
  // perl runs the `-e` code after a bare `-D` or `-F` (run-531 ALQ-1).
  assertBlocked(`perl -D -e 'unlink("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`perl -F -e 'unlink("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`perl -F -e 'unlink("/home/kimi/x")' /etc/hostname`, "deletion outside")
  assertBlocked(`perl -F -e 'use File::Path; rmtree("/home/kimi")'`, "deletion outside")
  // Attached values (`-I/tmp`, `-Mstrict`) and the allowed rows still work.
  assertBlocked(`perl -Mstrict -e 'unlink("/home/kimi/x")'`, "deletion outside")
  assertAllowed(`perl -I /tmp -e 'unlink("/tmp/wi869-x")'`)
  assertAllowed(`python3 -X utf8 -c "import shutil;shutil.rmtree('/tmp/wi869-x')"`)
  assertAllowed(`node --require /x -e "require('fs').rmSync('/tmp/wi869-x',{recursive:true})"`)
  assertAllowed("python3 -m pytest tests/ -q")
  assertAllowed("python3 -m json.tool")
})

test("an unlisted interpreter option does not end the walk to the eval flag (WI#876)", () => {
  // WI#876: the walk returned at the first word that did not start with `-`,
  // so an option outside INTERPRETER_VALUE_OPTIONS put its own value there and
  // the code after the flag was never read. Every row below was measured to
  // run the `-e`/`-c` code under real node 24 / python 3.14.
  assertBlocked(
    `node --disable-warning X -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`,
    "deletion outside",
  )
  assertBlocked(
    `node --import data:text/javascript, -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`,
    "deletion outside",
  )
  assertBlocked(
    `node --env-file /dev/null -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`,
    "deletion outside",
  )
  // The same hole on the python side: `--check-hash-based-pycs` takes a
  // separate value and is not in the table.
  assertBlocked(
    `python3 --check-hash-based-pycs always -c "import shutil; shutil.rmtree('/home/kimi/x')"`,
    "deletion outside",
  )
  // The WI#869 row and the controls keep their verdicts.
  assertBlocked(
    `node --require /x -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`,
    "deletion outside",
  )
  assertAllowed(
    `node --env-file /dev/null -e "require('fs').rmSync('/tmp/wi876-x',{recursive:true})"`,
  )
  assertAllowed(
    `python3 --check-hash-based-pycs always -c "import shutil; shutil.rmtree('/tmp/wi876-x')"`,
  )
  assertAllowed("python3 -m pytest tests/ -q")
  assertAllowed("node --version")
  assertAllowed("node app.js")
})

test("a one-liner is read behind any interpreter path (WI#890)", () => {
  // ONE_LINER_CALL allowed at most one directory before the name, so every
  // absolute path to a real interpreter in the worker image went unread:
  // /usr/bin/python3, /usr/bin/perl and /usr/local/bin/node.
  assertBlocked(`/usr/bin/python3 -c "import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`/usr/bin/perl -e "use File::Path; rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`/usr/local/bin/node -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  // Any number of directory parts, relative or absolute, with `~` or a
  // variable in the path, and quoted.
  for (const prefix of ["/bin/", "/usr/bin/", "/usr/local/bin/", "../bin/", "/opt/x/bin/", "~/bin/", "$HOME/bin/", "//usr/bin/"]) {
    assertBlocked(`${prefix}node -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  }
  assertBlocked(`"/usr/bin/python3" -c "import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  // Behind a launcher and inside a shell body.
  assertBlocked(`env /usr/bin/python3 -c "import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`timeout 5 /usr/bin/python3 -c "import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`bash -c '/usr/bin/python3 -c "import shutil; shutil.rmtree(\\"/home/kimi/x\\")"'`, "interpreter deletion")
  // The temp-root test and ordinary uses keep their verdicts.
  assertAllowed(`/usr/bin/python3 -c "import shutil; shutil.rmtree('/tmp/wi890-x')"`)
  assertAllowed(`/usr/local/bin/node -e "require('fs').rmSync('/tmp/wi890-x',{recursive:true})"`)
  assertAllowed(`/usr/bin/python3 -c "print(1)"`)
  assertAllowed("/usr/bin/python3 script.py")
  assertAllowed("/usr/bin/python3 -m pytest -q")
  assertAllowed("/usr/bin/env python3 script.py")
  assertAllowed("/usr/local/bin/node app.js")
  assertAllowed("/usr/local/bin/node server.js")
  assertAllowed("/usr/local/bin/node --version")
  assertAllowed("/usr/bin/perl -pe 's/a/b/' f")
})

test("a one-liner's code is read in every form the interpreter accepts (WI#890)", () => {
  // oneLinerCode matched the eval flag only as a whole word, so the code
  // attached to the flag was never read. Each attached form below runs under
  // the interpreter's own option syntax.
  assertBlocked(`python3 -c"import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -c'import shutil; shutil.rmtree("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`python3 -Ic"import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -I -c"import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`perl -e'use File::Path; rmtree("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`perl -e"use File::Path; rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`perl -MFile::Path -e'rmtree("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`perl -le'unlink("/home/kimi/x")'`, "deletion outside")
  assertBlocked(`node --eval="require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  // The same code after a blank keeps denying.
  assertBlocked(`node --eval "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  assertBlocked(`node -pe "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  assertBlocked(`perl -le "unlink('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`python3 -I -c "import shutil; shutil.rmtree('/home/kimi/x')"`, "deletion outside")
  // The temp-root test and the no-deletion rows keep their verdicts.
  assertAllowed(`python3 -c"import shutil; shutil.rmtree('/tmp/wi890-x')"`)
  assertAllowed(`node --eval="require('fs').rmSync('/tmp/wi890-x',{recursive:true})"`)
  assertAllowed(`python3 -c"print(1)"`)
  assertAllowed(`node --eval="console.log(1)"`)
  assertAllowed(`perl -pe's/a/b/' f`)
})

test("Perl option clusters keep scanning after numeric modifiers (AMN-1)", async () => {
  const { oneLinerCode } = await guardSyntax()
  const code = "'print 42'"
  for (const name of ["perl", "perl5.36.0"]) {
    for (const flag of ["-l0e", "-0e", "-00e", "-0777e", "-l012e", "-wl0e"]) {
      assert.equal(oneLinerCode(` ${flag} ${code}`, name)?.trim(), code)
      assert.equal(oneLinerCode(` ${flag}${code}`, name), code)
    }
  }
  assert.equal(oneLinerCode(" -0777 input.txt", "perl"), null)
  assert.equal(oneLinerCode(" -l0ne 'print' f", "perl")?.trim(), "'print' f")
  assert.equal(oneLinerCode(" -0777 -pe 's/a/b/' f", "perl")?.trim(), "'s/a/b/' f")
  for (const name of ["perl", "perl5.36.0"]) {
    for (const flag of ["-l0e", "-0e", "-00e", "-0777e", "-l012e", "-wl0e"]) {
      assertBlocked(`${name} ${flag} 'unlink(\"/home/kimi/x\")'`, "deletion outside")
    }
  }
  assertAllowed("/usr/bin/perl -l0ne 'print' f")
  assertAllowed("perl -0777 -pe 's/a/b/' f")
})

test("every name the image ships for an interpreter is read as it (WI#890)", () => {
  // /usr/local/bin/nodejs is a link to node and /usr/bin/perl5.36.0 is the
  // same file as /usr/bin/perl in the lane's base image. The perl version
  // changes with the base image, so the pattern must not hold one version.
  assertBlocked(`nodejs -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  assertBlocked(`/usr/local/bin/nodejs -e "require('fs').rmSync('/home/kimi/x',{recursive:true})"`, "deletion outside")
  assertBlocked(`perl5.36.0 -e "use File::Path; rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`/usr/bin/perl5.36.0 -e "use File::Path; rmtree('/home/kimi/x')"`, "deletion outside")
  assertBlocked(`perl5.40.0 -e "use File::Path; rmtree('/home/kimi/x')"`, "deletion outside")
  assertAllowed(`nodejs -e "require('fs').rmSync('/tmp/wi890-x',{recursive:true})"`)
  assertAllowed(`perl5.36.0 -e "use File::Path; rmtree('/tmp/wi890-x')"`)
  assertAllowed("nodejs --version")
  assertAllowed("nodejs app.js")
})

test("cp's destination option is the destination it writes (WI#869)", () => {
  // The cp device-write rule kept every non-dash word as an operand, so the
  // `-t` value read as a source and the real source as the destination. The
  // same walk now serves cp and mv (WI#849's operand reader).
  assertBlocked("cp -t /dev/sda1 /tmp/a", "block-device")
  assertBlocked("cp --target-directory /dev/sda1 /tmp/a", "block-device")
  assertBlocked("cp --target-directory=/dev/sda1 /tmp/a", "block-device")
  assertBlocked("cp -t/dev/sda1 /tmp/a", "block-device")
  assertBlocked("cp /tmp/a /dev/sda1", "block-device")
  assertBlocked("cp -S .bak /tmp/a /dev/sda1", "block-device")
  assertAllowed("cp -t /tmp/wi869-dest /tmp/a")
  assertAllowed("cp -S .bak a b")
  assertAllowed("cp a b")
  // mv's protected-tree rule keeps its verdicts through the shared reader.
  assertBlocked("mv -t /app/hooks /tmp/a", "protected tree")
  assertBlocked("mv --target-directory /app/hooks /tmp/a", "protected tree")
  assertAllowed("mv a b")
  assertAllowed("mv -S .bak a b")
})

test("env -S is a command line, not one word (WI#872)", () => {
  // GNU env's `-S`/`--split-string` value is one shell word but a whole
  // command line to env, and `env` was a transparent stage prefix that never
  // inspected its own options, so every row of the item's measured ALLOW
  // table named a listener the guard never saw as two words.
  assertBlocked('env -S "kimi server"', "kimi service mode")
  assertBlocked("env -S'kimi server'", "kimi service mode")
  assertBlocked('env --split-string "kimi server"', "kimi service mode")
  assertBlocked('env --split-string="kimi server"', "kimi service mode")
  assertBlocked('env -i -S "kimi server"', "kimi service mode")
  assertBlocked('env -u HOME -S "kimi server"', "kimi service mode")
  assertBlocked('/usr/bin/env -S "kimi server"', "kimi service mode")
  assertBlocked('busybox env -S "kimi server"', "kimi service mode")
  assertBlocked('env -S "kimi web"', "kimi service mode")
  assertBlocked('env -S "nc -l 9000"', "listener started from a task")
  assertBlocked('env -S "python3 -m http.server"', "listener started from a task")
  assertBlocked('env -S "socat TCP-LISTEN:9000 -"', "listener started from a task")
  // Every option spelling that still reaches the string: an attached value,
  // a cluster letter, a value-taking option's separate value, and the
  // long-option abbreviation getopt accepts.
  assertBlocked('env -Secho hi kimi server', "kimi service mode")
  assertBlocked('env -iS "kimi server"', "kimi service mode")
  assertBlocked('env -vS "kimi server"', "kimi service mode")
  assertBlocked('env -uFOO -S "kimi server"', "kimi service mode")
  assertBlocked('env -C /tmp -S "kimi server"', "kimi service mode")
  assertBlocked('env --chdir=/tmp --split-string="kimi server"', "kimi service mode")
  assertBlocked('env -a name -S "kimi server"', "kimi service mode")
  assertBlocked('env --s "kimi server"', "kimi service mode")
  assertBlocked('env --split "kimi server"', "kimi service mode")
  // env's own COMMAND words still follow the option value, so a listener
  // after the split string is the same denial.
  assertBlocked('env -S "echo hi" kimi server', "kimi service mode")
  // The string is split as coreutils 9.12 splits it: `\_` separates outside
  // quotes, `#` at a word start begins a comment, and `\c` ends the string.
  assertBlocked('env -S "kimi\\_server"', "kimi service mode")
  assertBlocked('env -S "kimi server # a comment"', "kimi service mode")
  // The control rows of the same table keep denying.
  assertBlocked("env kimi server", "kimi service mode")
  assertBlocked("env -i kimi server", "kimi service mode")
  assertBlocked("env -u HOME kimi server", "kimi service mode")
  assertBlocked("env FOO=1 kimi server", "kimi service mode")
  // A string whose words the hook cannot read is refused: `${NAME}` is text
  // the task chooses, so `${A} server` may be `kimi server`.
  assertBlocked('env -S "${A} server"', "env -S")
  assertBlocked('env -S "kimi ${X}"', "env -S")
  assertBlocked('env -S "kimi $X"', "env -S")
  assertBlocked('env -S "kimi${IFS}server"', "env -S")
  // Ordinary work keeps passing, including a quoted comment and `-p`.
  assertAllowed('env -S "echo hi"')
  assertAllowed('env -S "echo hi # kimi server"')
  assertAllowed('env -S "kimi -p hello"')
  assertAllowed('env -S "cargo check -j18"')
  // Inside the string the shell's own quotes are gone, so the words are
  // unquoted: quoting them in the string is what keeps them data, exactly as
  // for an unsplit command (WI#858's accepted cost).
  assertAllowed(`env -S "grep -rn 'kimi server' ."`)
  assertAllowed("env -i cargo check -j18")
  assertAllowed("env -u HOME cargo check -j18")
  // `env` stops reading options at its first command word: a later `-S` is
  // that command's argument, so it splits nothing.
  assertAllowed('env echo -S "kimi server"')
  assertAllowed('env - -S "kimi server"')
  assertAllowed('env -- -S "kimi server"')
  // A nested body is read the same way in either direction.
  assertBlocked(`bash -c 'env -S "kimi server"'`, "kimi service mode")
  assertBlocked(`env -S "bash -c 'kimi server'"`, "kimi service mode")
})

test("env resolves abbreviated long options before -S (WI#872 ALW-1)", () => {
  for (const option of ["--ch /tmp", "--u HOME", "--a argv0", "--e /dev/null", "--ch=/tmp"]) {
    assertBlocked(`env ${option} -S "kimi server"`, "kimi service mode")
  }
  // A signal option's optional value is attached, never the next word.
  assertBlocked('env --block-sig -S "kimi server"', "kimi service mode")
  assertAllowed('env --ch /tmp -S "echo hi"')
})

test("env reads split words as options again (WI#872 ALW-2)", () => {
  assertBlocked(`env -S "-S'kimi server'"`, "kimi service mode")
  assertBlocked(`env -S "-u HOME -S'kimi server'"`, "kimi service mode")
  assertBlocked(`env -S '--split-string="kimi server"'`, "kimi service mode")
  assertBlocked(`env -S '--ch /tmp --s="kimi server"'`, "kimi service mode")
  // The option can take its value from the original argv after the split.
  assertBlocked(`env -S "-i -S" "kimi server"`, "kimi service mode")
  assertAllowed(`env -S "-i -S'echo hi'"`)
  assertAllowed(`env -S "-- -S 'kimi server'"`)
  assertAllowed(`env -S "- -S 'kimi server'"`)
  assertAllowed(`env -S "FOO=1 echo -S 'kimi server'"`)
  assertBlocked(`env -S "${"-S ".repeat(32)}true"`, "cannot check listeners behind an env -S string")
})

test("env split strings separate on all unquoted ASCII whitespace (WI#872 ALW-3)", () => {
  for (const separator of [" ", "\t", "\n", "\r", "\v", "\f"]) {
    assertBlocked(`env -S "kimi${separator}server"`, "kimi service mode")
    assertAllowed(`env -S "printf %s 'kimi${separator}server'"`)
  }
  // Escapes put a control character in the current word, not between words.
  assertAllowed('env -S "printf %s kimi\\rserver"')
})

test("the decode-pipe stage reader steps over env's options (WI#872)", () => {
  // stageCommand treated `env` as a prefix word and stopped at its first
  // option, so every env spelling but a bare assignment read as no command
  // at all. Its options are now walked, and the same split string applies.
  assertBlocked("echo x | base64 -d | env -i bash", "decoded content piped")
  assertBlocked("echo x | base64 -d | env -u FOO bash", "decoded content piped")
  assertBlocked("echo x | base64 -d | env -C /tmp bash", "decoded content piped")
  assertBlocked("echo x | base64 -d | env --ch /tmp bash", "decoded content piped")
  assertBlocked("echo x | base64 -d | env -- bash", "decoded content piped")
  assertBlocked('echo x | base64 -d | env -S "bash"', "decoded content piped")
  assertBlocked('echo x | base64 -d | env -S "-i bash"', "decoded content piped")
  assertBlocked('echo x | env -S "-i base64 -d" | bash', "decoded content piped")
  assertBlocked('echo x | env -S "base64 -d" | bash', "decoded content piped")
  assertBlocked('echo x | env -S "base64 -d" | env -S "bash"', "decoded content piped")
  // The control rows keep their verdicts, and ordinary pipes stay allowed.
  assertBlocked("echo x | base64 -d | bash", "decoded content piped")
  assertBlocked("echo x | base64 -d | env bash", "decoded content piped")
  assertAllowed("echo hi | base64 -d | env -i grep x")
  assertAllowed('echo hi | env -S "base64 -d" | grep x')
})

test("the decode-pipe stage reader fails closed past the depth bound (WI#885)", () => {
  // `stageCommandFrom` returned an empty command name when `env` nesting hit
  // MAX_SHELL_BODY_DEPTH, which read as "this stage runs nothing". One extra
  // `env` therefore hid both the interpreter and the decoder side.
  for (const interpreter of ["sh", "bash", "python3"]) {
    assertBlocked(`echo aGk= | base64 -d | env env env env env ${interpreter}`, "decoded content piped")
  }
  assertBlocked("echo aGk= | env env env env env base64 -d | sh", "decoded content piped")
  assertBlocked('echo aGk= | base64 -d | env -S "env env env env sh"', "decoded content piped")
  assertBlocked('echo aGk= | base64 -d | env env env env -S "env sh"', "decoded content piped")
  // The depth-4 spelling keeps its verdict, while a plain command or no
  // command at all behind the prefix chain stays allowed.
  assertBlocked("echo aGk= | base64 -d | env env env env sh", "decoded content piped")
  assertAllowed("echo hi | env env env env env cat")
  assertAllowed("echo aGk= | base64 -d | env env env env env")
})

test("escaped quotes and every Perl deletion operand are read (WI#840)", () => {
  // WI#832 read only the single-quoted operand spelling. A one-liner wrapped
  // in double quotes reaches Perl with the inner quotes unescaped, so
  // `rmtree \"<path>\"` deletes exactly as `rmtree '<path>'` does.
  assertBlocked(`perl -e "use File::Path; rmtree \\"/workspace\\""`, "deletion outside")
  assertBlocked(`perl -e "unlink \\"/etc/passwd\\""`, "deletion outside")
  assertBlocked(`perl -e "rmdir \\"/workspace/src\\""`, "deletion outside")
  assertAllowed(`perl -e "use File::Path; rmtree \\"/tmp/wi840-x\\""`)
  // A Perl deletion takes a comma list; checking only the first operand left
  // every later path unread.
  assertBlocked(`perl -e 'unlink "/tmp/wi840-x", "/home/kimi/y"'`, "deletion outside")
  assertBlocked(`perl -MFile::Path -e 'rmtree("/tmp/wi840-x", "/etc/passwd")'`, "deletion outside")
  assertBlocked(`perl -e "unlink \\"/tmp/wi840-x\\", \\"/etc/passwd\\""`, "deletion outside")
  assertAllowed(`perl -e 'unlink "/tmp/wi840-a", "/tmp/wi840-b"'`)
  // Unescaping the shell spelling must not turn a string literal into a call.
  assertAllowed(`perl -e "print \\"unlink\\", \\"/home/kimi/x\\""`)
})

