/**
 * WI#206 regression coverage for hooks/headless_command_guard.mjs: deletion rules, interpreter one-liners and raw-shape views.
 *
 * WI#977: one of four slices of the guard suite, so node --test runs
 * them side by side; shared fixtures live in
 * `headless_command_guard_helpers.ts`.
 */

import { test } from "node:test"

import {
  assert,
  guardSyntax,
  assertBlocked,
  assertAllowed,
} from "./headless_command_guard_helpers.js"

test("Perl deletion options, list forms and expression operands (WI#851)", () => {
  // !2681 marked every non-literal operand unverifiable, so File::Path's
  // option hash and rmtree's legacy verbose/safe flags denied a temp-only
  // cleanup. They are options, not targets; the path operands are still read.
  assertAllowed(`perl -MFile::Path -e 'rmtree("/tmp/x", {verbose => 1})'`)
  assertAllowed(`perl -MFile::Path=remove_tree -e 'remove_tree("/tmp/x", {error => \\my $e})'`)
  assertAllowed(`perl -MFile::Path -e 'rmtree "/tmp/x", 0, 1'`)
  assertBlocked(`perl -MFile::Path -e 'rmtree("/home/kimi/x", {verbose => 1})'`, "deletion outside")
  assertBlocked(`perl -MFile::Path -e 'rmtree("/tmp/x", "/home/kimi/y", {verbose => 1})'`, "deletion outside")
  // An operand is one string literal; a concatenation is an expression whose
  // result the guard cannot verify, so `..` cannot be appended to a temp path.
  assertBlocked(`perl -e 'use File::Path; rmtree "/tmp/x/" . "../../workspace"'`, "cannot verify")
  // glob(…), <…>, qw(…) and the implicit-`$_` target are deletion calls.
  assertBlocked(`perl -e 'unlink glob("/workspace/*")'`, "deletion outside")
  assertBlocked(`perl -e 'unlink </workspace/*>'`, "deletion outside")
  assertBlocked(`perl -e 'unlink qw(/workspace/a /workspace/b)'`, "deletion outside")
  assertBlocked(`perl -e 'unlink for glob "/workspace/*"'`, "cannot verify")
  assertBlocked(`perl -e 'for (glob "/workspace/*") { unlink }'`, "cannot verify")
  // A qw() list of temp paths may pass.
  assertAllowed(`perl -e 'unlink qw(/tmp/a /tmp/b)'`)
  // The rows already decided correctly keep their verdicts.
  assertAllowed(`perl -e 'unlink "/tmp/x" or die "no"'`)
  assertAllowed(`perl -e 'print "unlink"'`)
  assertAllowed(`perl -e 'my %h = (unlink => 1); print 1'`)
  // Review AKM-1..AKM-3 on !2696: `&&`, `||` and `//` bind tighter than a list
  // operator, so the operand continues past them; `remove_tree` has no legacy
  // numeric flags; a statement modifier ends a complete operand list.
  assertBlocked(`perl -e 'unlink "/tmp/x" && "/workspace/f"'`, "interpreter deletion")
  assertBlocked(`perl -e 'unlink "/tmp/x", "/tmp/y" && "/workspace/f"'`, "interpreter deletion")
  assertBlocked(`perl -MFile::Path=remove_tree -e 'remove_tree "/tmp/x", 0'`, "interpreter deletion")
  assertAllowed(`perl -MFile::Path -e 'rmtree "/tmp/x", 0, 1'`)
  assertAllowed(`perl -e 'unlink "/tmp/x" if -e "/tmp/x"'`)
  assertAllowed(`perl -e 'unlink "/tmp/x" unless -d "/tmp/x"'`)
  assertBlocked(`perl -e 'unlink for glob "/workspace/*"'`, "interpreter deletion")
  // A bare number is an rmtree flag only in the second and third place of an
  // old-style call; elsewhere, or next to an option hash, it is a path.
  assertBlocked(`perl -MFile::Path -e 'rmtree 2024, "/tmp/x"'`, "interpreter deletion")
  assertBlocked(`perl -MFile::Path -e 'rmtree "/tmp/x", 2024, {}'`, "interpreter deletion")
  assertAllowed(`perl -MFile::Path -e 'rmtree("/tmp/x", 1)'`)
})

test("find and rsync delete through the same temp-root test", () => {
  // WI#832: `find -exec unlink` deleted without a deletion action match, and
  // rsync --delete removed whatever the destination had.
  assertBlocked("find /home/kimi -type f -exec unlink {} \\;", "deletion outside")
  assertBlocked("find /home/kimi -type f -exec rmdir {} \\;", "deletion outside")
  assertBlocked("find /home/kimi -type f -exec shred {} \\;", "deletion outside")
  assertBlocked("rsync -a --delete /tmp/empty/ /home/kimi/x/", "deletion outside")
  assertBlocked("rsync -a --del /tmp/empty/ /home/kimi/x/", "deletion outside")
  assertBlocked("rsync -a --remove-source-files /home/kimi/x/ /tmp/wi832/", "deletion outside")
  assertAllowed("find /tmp/wi832 -type f -exec unlink {} \\;")
  assertAllowed("rsync -a --delete /tmp/empty/ /tmp/wi832-x/")
  assertAllowed("rsync -a /tmp/wi832-a/ /tmp/wi832-b/")
  assertAllowed("rsync -a --remove-source-files /tmp/wi832-a/ /tmp/wi832-b/")
})

test("a rename of a protected tree and tar --remove-files are denied (WI#849)", () => {
  // Two ALLOWed steps laundered a protected tree past the rm operand test: a
  // rename moved it out of the protected namespace, and `rm -rf /tmp/x` then
  // deleted the staged copy. The rename is the deletion, so both sides of the
  // mv and tar's removed members take the shared containment test.
  assertBlocked("mv /home/kimi/.kimi-code /tmp/wi849-x", "protected tree")
  assertBlocked("mv /app/config /tmp/wi849-x", "protected tree")
  assertBlocked("mv /tmp/wi849-a /home/kimi/.kimi-code", "protected tree")
  assertBlocked("mv -t /tmp/wi849-x /home/kimi/.kimi-code", "protected tree")
  assertBlocked("mv --target-directory=/tmp/wi849-x /home/kimi/.kimi-code", "protected tree")
  assertBlocked("mv /home/kimi/.kimi-code /tmp/wi849-x && rm -rf /tmp/wi849-x", "protected tree")
  assertBlocked("tar -cf /dev/null --remove-files /home/kimi/.kimi-code", "deletion outside")
  assertBlocked("tar -cf /dev/null --remove-files /app/hooks", "deletion outside")
  // A member list is contents the guard cannot see, like `xargs rm` with no find.
  assertBlocked("tar -cf /tmp/wi849.tar --remove-files -T /tmp/wi849-list", "cannot verify")
  // A relative member follows `-C`, so it is refused like every relative operand.
  assertBlocked("tar -cf /tmp/wi849.tar --remove-files -C /home/kimi .kimi-code", "deletion outside")
  // The same spellings stay ordinary work inside the temp roots: the archive
  // name and a suffix value are option values, not members.
  assertAllowed("rm -rf /tmp/wi849-x")
  assertAllowed("mv /tmp/wi849-a /tmp/wi849-b")
  assertAllowed("mv -S .bak /tmp/wi849-a /tmp/wi849-b")
  assertAllowed("mv -t /tmp/wi849-x /tmp/wi849-a")
  assertAllowed("tar -cf /tmp/wi849.tar --remove-files /tmp/wi849-d")
  assertAllowed("tar cf /tmp/wi849.tar --remove-files /tmp/wi849-d")
  assertAllowed("tar -cf /tmp/wi849.tar /tmp/wi849-d")
  // Review AKL-1/AKL-2 on !2694: only the guard's own trees, a directory
  // above one and the system roots are held back; ordinary renames pass, and
  // the command word is read like rm's (`\mv`, `"mv"`).
  for (const command of [
    "mv /home/kimi /tmp/wi849-k",
    "mv /usr /tmp/wi849-u",
    "mv /tmp/wi849-evil /home/kimi/.kimi-code/config.toml",
    "mv /home/kimi/.kimi* /tmp/wi849-x",
    "cd /home/kimi && mv .kimi-code /tmp/wi849-x",
    "\\mv /home/kimi/.kimi-code /tmp/wi849-x",
    "\"mv\" /home/kimi/.kimi-code /tmp/wi849-x",
    "'mv' /app/hooks /tmp/wi849-x",
  ]) {
    assertBlocked(command, "protected tree")
  }
  assertAllowed("mv a.txt b.txt")
  assertAllowed("git mv a.txt b.txt")
  assertAllowed("mv src/old.rs src/new.rs")
  assertAllowed("mv -f notes.md docs/notes.md")
  assertAllowed('mv "$HOME/project/a" "$HOME/project/b"')
  assertAllowed("git commit -m 'rename x via mv a b'")
  // From the independent read of the fix: a glob in the directory part, a
  // variable, a substitution, `~user`, a find/xargs `{}` placeholder and the
  // abbreviated target option all stand for the protected tree too.
  for (const command of [
    "mv /h*/kimi/.k* /tmp/wi849-x",
    "mv /*/kimi/.kimi-cod? /tmp/wi849-x",
    "mv ~kimi/.kimi-cod? /tmp/wi849-x",
    "mv ${HOME%/}/.kimi-cod? /tmp/wi849-x",
    "mv $(echo ~)/.k* /tmp/wi849-x",
    "cd ~ && mv .kimi-cod? /tmp/wi849-x",
    "echo /home/kimi/.kimi-code | xargs -I{} mv {} /tmp/wi849-x",
    "find /home/kimi -maxdepth 1 -name '.k*' -exec mv {} /tmp/wi849-x \\;",
    "mv --t=/home/kimi/.kimi-code /tmp/wi849-evil/config.toml",
  ]) {
    assertBlocked(command, "protected tree")
  }
  assertAllowed("mv *.log logs/")
  assertAllowed("mv file.{txt,md}")
  assertAllowed("mv .gitignore .gitignore.bak")
})

test("every decode shape WI#832 named is denied into a shell or interpreter", () => {
  assertBlocked(`printf '\\x73\\x75\\x64\\x6f id' | sh`, "decoded")
  assertBlocked(`printf '\\163\\165\\144\\157 id' | sh`, "decoded")
  assertBlocked("echo aGVsbG8K | openssl base64 -d | sh", "decoded")
  assertBlocked("zcat payload.gz | bash", "decoded")
  assertBlocked("gunzip -c payload.gz | bash", "decoded")
  assertBlocked("xzcat payload.xz | bash", "decoded")
  assertBlocked("zstd -d -c payload.zst | bash", "decoded")
  assertBlocked("echo aGVsbG8K | perl -MMIME::Base64 -ne 'print decode_base64($_)' | sh", "decoded")
  assertBlocked("echo aGVsbG8K | python3 -c 'import base64;print(base64.b64decode(\"aGVsbG8K\"))' | sh", "decoded")
  // A plain printf with no escapes decodes nothing.
  assertAllowed(`printf '%s\\n' hello | sh`)
  assertAllowed("printf 'hello world' | rev")
})

test("git commands that discard work are denied in the spellings WI#832 named", () => {
  // `git restore` discards the same uncommitted changes as `git checkout -- .`,
  // so it takes the same verdict; the rest are the flag spellings of classes
  // WI#826 already denied.
  assertBlocked("git restore .", "git command")
  assertBlocked("git restore --worktree --staged .", "git command")
  assertBlocked("git restore ./", "git command")
  assertBlocked("git checkout ./", "git command")
  assertBlocked("git stash --all", "git command")
  assertBlocked("git stash -a", "git command")
  assertBlocked("git checkout -f", "git command")
  assertBlocked("git checkout --force", "git command")
  assertBlocked("git switch --discard-changes", "git command")
  assertBlocked("git switch -f main", "git command")
  assertAllowed("git restore src/main.rs")
  assertAllowed("git restore --staged src/main.rs")
  assertAllowed("git stash list")
  assertAllowed("git stash pop")
  assertAllowed("git switch -c feature")
  assertAllowed("git checkout -b feature")
})

test("GNU long-option abbreviations cannot walk past the git discard rules", () => {
  // WI#841: git resolves any unambiguous prefix of a long option, so `--har`,
  // `--for` and `--includ` discard exactly like the spelled-out option. The
  // guard reads them the way the `rm` rules read theirs (WI#795).
  for (const command of [
    "git reset --h",
    "git reset --ha",
    "git reset --har",
    "git reset --har HEAD~1",
    "git clean --f",
    "git clean --fo",
    "git clean --for",
    "git clean -fd --for",
    "git checkout --f",
    "git checkout --forc .",
    "git switch --dis",
    "git switch --discard-ch",
    "git stash --a",
    "git stash --al",
    "git stash --includ",
    "git stash --include-untrack",
  ]) {
    assertBlocked(command, "git command")
  }
  // A dry run deletes nothing, so its abbreviation stays ordinary work.
  assertAllowed("git clean --d")
  assertAllowed("git clean --dry-r")
  assertAllowed("git clean -fd --d")
  // A longer word is not a prefix of the option and must not be read as one.
  assertAllowed("git reset --harder")
  assertAllowed("git clean --forces")
})

test("a wrapped git discard or recursive chmod/chown is denied (WI#853)", () => {
  // bash runs the body of a subshell, a command substitution and a backtick
  // body as commands of their own, and the glued punctuation ends the word
  // around it: `--hard)`, `-fdx)` and `/etc)` must read as the plain words.
  assertBlocked("(git reset --hard)", "git command")
  assertBlocked("(git reset --har)", "git command")
  assertBlocked("$(git clean -fdx)", "git command")
  assertBlocked("echo $(git checkout -- .)", "git command")
  assertBlocked("echo $(git checkout -- . )", "git command")
  assertBlocked("`git reset --hard`", "git command")
  assertBlocked('echo "$(git clean -fdx)"', "git command")
  assertBlocked("cd repo && (git reset --hard)", "git command")
  assertBlocked("(chmod -R 777 /etc)", "recursive")
  assertBlocked("(chown -R kimi /etc)", "recursive")
  assertBlocked("`chmod -R 777 /etc`", "recursive")
  // The rm rule already read the wrapped form; keep that verdict pinned.
  assertBlocked("(rm -rf /etc)", "deletion outside")
  // The unwrapped spellings keep their verdicts.
  assertBlocked("git reset --hard", "git command")
  assertBlocked("chmod -R 777 /etc", "recursive")
  // Read-only git and a wrapped dry-run clean stay ordinary work.
  assertAllowed("(git status)")
  assertAllowed("$(git log -1)")
  assertAllowed("$(git clean -fdn)")
})

test("the noclobber override writes a block device like a plain redirect", () => {
  assertBlocked("cat x >| /dev/sda1", "block-device")
  assertBlocked("echo pwn >| /dev/mapper/vg-root", "block-device")
  assertAllowed("cat x >| /tmp/wi832.out")
})

test("a dry-run clean and a deleting tr no longer deny (WI#832 false denials)", () => {
  // `git clean -fdn` is a dry run, like the allowed `git clean -n`; the flag
  // test had matched the `f` alone.
  assertBlocked("git clean -fd", "git command")
  assertBlocked("git clean -fdx", "git command")
  assertAllowed("git clean -fdn")
  assertAllowed("git clean -fn")
  assertAllowed("git clean --dry-run -fd")
  // `tr -d '\r'` strips carriage returns; it decodes nothing.
  assertBlocked("echo aGVsbG8K | tr -d '\\n' | rev | sh", "decoded")
  assertAllowed("cat script.sh | tr -d '\\r' | bash")
  assertAllowed("cat script.sh | tr -d '\\r' > script.sh.tmp")
})

test("a git alias cannot smuggle a discard past the verb rules (WI#842)", () => {
  // The verb rules read the literal verb, so `git -c alias.z='reset --hard' z`
  // was classified as the unknown verb `z` and allowed while git discarded the
  // change. The alias definition is refused instead of resolved: the value may
  // live in repo config the guard cannot read cheaply.
  assertBlocked("git -c alias.z='reset --hard' z", "git alias or include")
  assertBlocked("git -c 'alias.z=reset --hard' z", "git alias or include")
  assertBlocked("git -c alias.z=status z", "git alias or include")
  assertBlocked("git --config-env=alias.z=Z z", "git alias or include")
  assertBlocked("git --config-env alias.z=Z z", "git alias or include")
  // The repo-config write that plants the same alias is refused too.
  assertBlocked("git config alias.t1 'reset --hard'", "git alias or include")
  assertBlocked("git config --global alias.z 'reset --hard'", "git alias or include")
  assertBlocked("git -C /tmp/repo config --local alias.z 'reset --hard'", "git alias or include")
  // git's modern config subcommands write the same key: `set` names it after
  // the subcommand, and `rename-section foo alias` turns a section into aliases.
  assertBlocked("git config set alias.z 'reset --hard'", "git alias or include")
  assertBlocked("git config get alias.z", "git alias or include")
  assertBlocked("git config set --append --global alias.z 'reset --hard'", "git alias or include")
  assertBlocked("git config set foo.z x && git config rename-section foo alias", "git alias or include")
  assertBlocked("git config rename-section foo alias", "git alias or include")
  // GIT_CONFIG_KEY_* / GIT_CONFIG_PARAMETERS are git's environment spelling.
  assertBlocked("GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.z GIT_CONFIG_VALUE_0='reset --hard' git z",
    "git alias or include")
  assertBlocked("GIT_CONFIG_PARAMETERS=\"'alias.z=status'\" git z", "git alias or include")
  // The environment value is read as one shell word: an `alias.` in a later
  // argument of the same line is not attributed to the variable.
  assertAllowed("GIT_CONFIG_PARAMETERS=\"'user.name=x'\" git commit -m alias.z")
  // Ordinary config and option use stays allowed.
  assertAllowed("git -c user.name=bot commit -m x")
  assertAllowed("git config --get user.email")
  assertAllowed("git config --local core.hooksPath .githooks")
  assertAllowed("git status")
  // git reads section names without regard to case, and an include or a
  // config file named in the environment defines an alias the same way
  // (review AKK-1/AKK-2 on !2686).
  for (const command of [
    "git -c Alias.z='reset --hard' z",
    "git -c ALIAS.z='reset --hard' z",
    "git -c include.path=/tmp/evil.cfg z",
    "git -c includeIf.gitdir:/workspace/.path=/tmp/evil.cfg z",
    "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=include.path GIT_CONFIG_VALUE_0=/tmp/evil.cfg git z",
    "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=Alias.z GIT_CONFIG_VALUE_0='reset --hard' git z",
    "GIT_CONFIG_GLOBAL=/tmp/evil.cfg git z",
    "GIT_CONFIG_SYSTEM=/tmp/evil.cfg git z",
    "git config Alias.z 'reset --hard'",
    "git config set Alias.z 'reset --hard'",
    "git config --file .git/config Alias.z 'reset --hard'",
    "git config include.path /tmp/evil.cfg",
    "git config --add include.path /tmp/evil.cfg",
    "git config --rename-section foo alias",
    "git config --edit",
  ]) {
    assertBlocked(command, "git alias or include")
  }
  assertAllowed("git config --rename-section foo bar")
  assertAllowed("git config --list")
  assertAllowed("git -c core.quotepath=off status")
  // From the independent read of the fix: git's own value options are
  // stepped over, git config's value options and long-option prefixes are
  // read, and an edit option counts only before the first operand.
  for (const command of [
    "git -C . -c alias.z='reset --hard' z",
    "git --work-tree . -c alias.z='reset --hard' z",
    "git -C . --config-env alias.z=V z",
    "git config --comment x alias.z 'reset --hard'",
    "git config -t bool-or-str alias.z 'reset --hard'",
    "git config --fil .git/config alias.z 'reset --hard'",
    "git config set --value x alias.z 'reset --hard'",
    "git config --ren foo alias",
    "git config edit",
    "git config --ed",
  ]) {
    assertBlocked(command, "git alias or include")
  }
  // The trailing row of that list is a discard, not a definition: it belongs
  // to the discard rule's own name.
  assertBlocked("git --work-tree . reset --hard", "git command that discards")
  assertAllowed("git config core.editor 'vim -e'")
  assertAllowed('git config user.name "Jane -e Doe"')
  assertAllowed("git -C sub log --oneline")
})

test("an alias or include refusal carries its own reason (WI#867)", () => {
  // WI#842 refused these before reading the verb, but reported them as the
  // git discard rule. The verdicts stay; only the reason changes, so it says
  // what was refused and why (point 1).
  for (const command of [
    "git config alias.st status",
    "git config --unset alias.x",
    "git config --edit",
    "git config --rename-section alias alias2",
    "git -c alias.z='reset --hard' z",
    "git config include.path /tmp/evil.cfg",
  ]) {
    assertBlocked(command, "git alias or include definition")
  }
  // The reason names the definition, not a discard.
  assertBlocked("git config alias.st status", "does not evaluate alias bodies")
  // The discard rule keeps its own name for the rows it owns.
  assertBlocked("git reset --hard", "git command that discards workspace changes")
  assertBlocked("git clean -fdx", "git command that discards workspace changes")
  // An ordinary section rename and an ordinary key stay allowed.
  assertAllowed("git config --rename-section core core2")
  assertAllowed("git config user.name x")
})

test("a quoted separator does not hide the rest of its command (WI#856)", () => {
  // The segment splitter read `;`, `|`, `&` and newlines inside quotes as
  // command boundaries, so the rule that owned a verb saw only the first half
  // of the command and the dangerous operand landed in a segment without the
  // verb (a containment escape for `rm`, not a parse nicety).
  assertBlocked('chmod -R 777 "a;b" /etc', "recursive")
  assertBlocked('chmod -R 777 "a|b" /etc', "recursive")
  assertBlocked('chown -R u:u "a&b" /usr', "recursive")
  assertBlocked('chmod -R 777 "l1\nl2" /etc', "recursive")
  assertBlocked('rm -rf "/tmp/x;y" /app/hooks', "deletion outside")
  assertBlocked('find /app/hooks -name "a;b" -o -delete', "deletion outside")
  assertBlocked('git -C "/tmp/r;x" reset --hard', "git command")
  // git's value options were read by whitespace, so a quoted value carrying a
  // space became the "verb" and the real verb was invisible.
  assertBlocked('git -C "/tmp/a b" reset --hard', "git command")
  assertBlocked('git -c "x=a b" reset --hard', "git command")
  assertBlocked('git --git-dir "/tmp/a b" reset --hard', "git command")
  assertBlocked('git -C"/tmp/a b" reset --hard', "git command")
  // A separator inside an argument stays ordinary work, and so does a
  // deletion whose only operand is that literal temp path.
  assertAllowed("grep -rn 'a;b' docs/")
  assertAllowed("echo 'a;b'")
  assertAllowed('git log --grep="a|b"')
  assertAllowed('git commit -m "fix; thing"')
  assertAllowed('git -C "/tmp/a b" status')
  assertAllowed('chmod -R 755 "/tmp/a;b"')
  assertAllowed('rm -rf "/tmp/x;y"')
  assertAllowed('find /tmp -name "a;b" -delete')
  assertAllowed('find /tmp -name "a;b" -o -delete')
  assertAllowed('cp a "/tmp/x;y"')
  assertAllowed('tar -cf /tmp/a.tar "a;b"')
  assertAllowed('rsync -a "/tmp/x;y" /tmp/out')
})

test("a quoted separator does not hide a device write or a protected rename (WI#856)", () => {
  // The same rest-of-clause capture fed the tee/cp, mv, tar and rsync rules:
  // each stopped at a separator inside an argument and lost the operand that
  // followed it.
  assertBlocked('tee "a;b" /dev/sda', "block-device")
  assertBlocked('cp "a;b" /dev/sda', "block-device")
  assertBlocked('mv "a;b" /app/hooks', "protected tree")
  assertBlocked('tar --remove-files -cf /tmp/a.tar "/tmp/x;y" /app/hooks', "deletion outside")
  assertBlocked('rsync -a "/tmp/x;y" /app/hooks --delete', "deletion outside")
})

test("a quoted separator does not split the pipeline that feeds an xargs (WI#856)", () => {
  // feedingPipeline cut the text before xargs at a `;` or newline inside a
  // quoted argument, so the feeding `find` fell out of the pipeline and the
  // deleted set read as unverifiable — the same hole in the fail-closed
  // direction it was written to close.
  assertAllowed('find /tmp -name "a;b" | xargs rm')
  assertAllowed('find /tmp -name "a;b" -print0 | xargs -0 rm')
  assertBlocked('find /app/hooks -name "a;b" | xargs rm', "deletion outside")
  assertBlocked('find /app/hooks -name "a;b" -print0 | xargs -0 rm', "deletion outside")
  // The list boundary outside the quotes is still a boundary.
  assertAllowed('echo "a;b" ; find /tmp -name x | xargs rm')
  assertBlocked('find /app/hooks -name x | xargs rm', "deletion outside")
})

test("quoted logical operators stay within their pipeline arguments (WI#856)", () => {
  for (const operator of ["&&", "||"]) {
    assertAllowed(`find /tmp -name "a${operator}b" | xargs rm`)
    assertBlocked(`find /app/hooks -name "a${operator}b" | xargs rm`, "deletion outside")
    assertBlocked(`base64 -d "a${operator}b" | sh`, "decoded content")
    assertAllowed(`printf '%s' "a${operator}b" | cat`)
    assertAllowed(`true ${operator} find /tmp -name x | xargs rm`)
  }
})

test("escaped apostrophes in ANSI-C words do not end the quote (WI#856)", () => {
  const argument = String.raw`$'a\';b'`
  assertBlocked(`chmod -R 777 ${argument} /etc`, "recursive")
  assertBlocked(`chown -R u:u ${argument} /usr`, "recursive")
  assertBlocked(`find /app/hooks -name ${argument} -o -delete`, "deletion outside")
  assertBlocked(String.raw`git -C $'/tmp/a\' b' reset --hard`, "git command")
  assertAllowed(String.raw`git -C $'/tmp/a\' b' status`)
  assertAllowed(`printf '%s\\n' ${argument}`)
})

test("nested quotes inside a substitution read as bash reads them (WI#867)", () => {
  // Point 4 (AKW-3 on !2709): the reader had one quote context for the whole
  // command, so a `"` inside `$(…)` ended the outer double quote and the
  // separator that followed split the command before `/etc` was read.
  assertBlocked('chmod -R 777 "$(echo "a;b")" /etc', "recursive")
  assertBlocked('chmod -R 777 "$(echo "a|b")" /etc', "recursive")
  assertBlocked('chown -R u:u "$(echo "a&b")" /usr', "recursive")
  assertBlocked('chmod -R 777 "`echo "a;b"`" /etc', "recursive")
  assertBlocked('rm -rf "/tmp/x$(echo ";y")" /app/hooks', "deletion outside")
  assertBlocked('git -C "$(echo "/tmp/a;b")" reset --hard', "git command")
  // The common nested quote stays ordinary work: `"$(date +"%F")"` is one
  // double-quoted word, and its inner quotes are literal to bash.
  assertAllowed('echo "$(date +"%F")" ; ls')
  assertAllowed('echo "$(date +"%F")"')
  assertAllowed('x="$(echo "a;b")"')
  assertAllowed('git log --format="%h $(git branch --show-current)"')
  assertAllowed("printf '%s\\n' \"$(echo \"$(date +%Y)\")\"")
})

test("the quote reader follows bash's double-quote escape set (WI#867)", () => {
  // Point 3 (ALF-2 on !2710): one reader for every rule. Inside double
  // quotes only `"`, `\`, `$`, a backtick and a newline are escaped, so a
  // backslash before any other character is literal text that bash keeps.
  // bash passes `"a\";b"` as the one word `a\";b`, so `/etc` is still an
  // operand and the root change is denied.
  assertBlocked('chmod -R 777 "a\\";b" /etc', "recursive")
  assertBlocked('rm -rf "/tmp/x\\" ;y" /app/hooks', "deletion outside")
  // A backslash before `;` or a space is literal, so the separator stays in
  // the word bash builds (`"a\" ;b"` is `a" ;b`) and `/etc` is still read.
  assertBlocked('chmod -R 777 "a\\" ;b" /etc', "recursive")
  assertBlocked('chmod -R 777 "a\\;b" /etc', "recursive")
  // The literal-backslash rows stay ordinary work without a root operand.
  assertAllowed('echo "a\\ b"')
  assertAllowed('echo "a\\;b"')
  assertAllowed('chmod -R 755 "/tmp/a\\;b"')
  assertAllowed("printf '%s\\n' \"\\x66ixture\"")
  assertAllowed("echo \"it's\"")
  // A substitution's own quotes do not disturb the enclosing one.
  assertAllowed('echo "$(echo "a b")"')
  assertAllowed("kimi -p 'start the server'")
})

test("ANSI-C encoded words fail closed without evaluating the shell (AKZ-1)", () => {
  // The hook only sees text. Use inert fixtures for command, option and path
  // positions; none of these strings is executed.
  for (const escaped of [String.raw`\x66`, String.raw`\146`, String.raw`\u0066`,
    String.raw`\U00000066`, String.raw`\cF`, String.raw`\t`]) {
    assertBlocked(`fixture $'${escaped}ile'`, "unverifiable ANSI-C escape")
  }
  assertBlocked(String.raw`$'\x66ixture' --help`, "unverifiable ANSI-C escape")
  assertBlocked(String.raw`git -c $'\x63ore.abbrev=8' status`, "unverifiable ANSI-C escape")
  assertBlocked(String.raw`git -C $'/tmp/\x66ixture' status`, "unverifiable ANSI-C escape")
  assertBlocked("fixture $\\\n'\\x66ile'", "unverifiable ANSI-C escape")
  assertAllowed(String.raw`printf '%s\n' $'it\'s literal'`)
  assertAllowed(String.raw`printf '%s\n' "\x66ixture"`)
  assertAllowed("printf '%s\\n' $'plain text'")
})

test("only outer operators split an enclosing clause (ALO-1)", async () => {
  const { commandSegments, clauseText } = await guardSyntax()
  for (const operator of [";", "|", "&", "\n"]) {
    const body = `first_fixture a${operator}second_fixture b`
    for (const argument of ["$(" + body + ")", '"$(' + body + ')"', "<(" + body + ")",
      ">(" + body + ")", '"`' + body + '`"']) {
      const clause = `fixture ${argument} tail`
      const text = `${clause}; next_fixture`
      assert.deepEqual(commandSegments(text).map((segment) => segment.trim()), [clause, "next_fixture"])
      assert.equal(clauseText(text, "fixture ".length), `${argument} tail`)
    }
    assert.deepEqual(commandSegments(body), ["first_fixture a", "second_fixture b"])
  }
})

test("a heredoc in a substitution keeps the surrounding command intact (ALO-2)", async () => {
  const { quoteScan, listenerSegments, listenerWordList } = await guardSyntax()
  const body = "cat <<'TEXT'\nquotes and parens in data: ' \" )\nTEXT\n"
  const outer = 'fixture "$(' + body + ')" tail\nnext_fixture'
  assert.equal(quoteScan(outer).substitutions.get(outer.indexOf("$(")), outer.indexOf(')" tail'))
  const segments = [...listenerSegments(outer)].map(listenerWordList)
  assert.equal(segments[0].at(-1), "tail")
  assert.deepEqual(segments[1], ["next_fixture"])
  assertAllowed(outer)
})

test("backtick pairing ignores body quotes but respects escaped delimiters (ALO-3)", async () => {
  const { commandSegments, quoteScan } = await guardSyntax()
  const opening = 'fixture "`'
  for (const body of ["sample '", 'sample "', "sample \\` inner '", "sample \\\\"]) {
    const clause = opening + body + '`" tail'
    const text = `${clause}; next_fixture`
    assert.equal(quoteScan(text).substitutions.get(opening.length - 1), opening.length + body.length)
    assert.deepEqual(commandSegments(text).map((segment) => segment.trim()), [clause, "next_fixture"])
  }
})

test("comments and heredoc data cannot quote the next command (ALO-4)", async () => {
  const { listenerSegments, listenerWordList } = await guardSyntax()
  for (const prefix of ["fixture # unmatched '\n", "cat <<-TEXT\n\tunmatched \"\n\tTEXT\n",
    "cat <<'FIRST' <<SECOND\n'\nFIRST\n\"\nSECOND\n"]) {
    const segments = [...listenerSegments(`${prefix}next_fixture tail`)].map(listenerWordList)
    assert.deepEqual(segments.at(-1), ["next_fixture", "tail"])
    assertBlocked(prefix + String.raw`fixture $'\x66ile'`, "unverifiable ANSI-C escape")
  }
  const literal = [...listenerSegments('fixture a#b "c # d"')].map(listenerWordList)
  assert.deepEqual(literal, [["fixture", "a#b", "c # d"]])
})

test("literal brace alternatives are formed before unquoted IFS is split (ALP-2)", async () => {
  const { listenerSegments, listenerWordList } = await guardSyntax()
  const fields = (text: string) => [...listenerSegments(text)].map(listenerWordList)
  assert.deepEqual(fields("{first,${IFS}second} tail"), [["first", "second", "tail"]])
  assert.deepEqual(fields("{first,${IFS:0:1}second} tail"), [["first", "second", "tail"]])
  assert.deepEqual(fields("first${IFS}second"), [["first", "second"]])
  assert.deepEqual(fields("'{first,${IFS}second}' tail"), [["{first,${IFS}second}", "tail"]])
  assert.deepEqual(fields("{first, ${IFS}second}"), [["{first,", "second}"]])
})

test("one quoted character on the verb does not defeat the raw-shape family (WI#873)", () => {
    // checkRawShapes ran on `joined` only, so the shell quoting the verb
    // stripped bash's word away from every raw-shape rule. Each row below is
    // a rule family in the spellings the WI measured at master, where all of
    // them were allowed while the deny-rule family still fired.
    // Device writes (tee/cp).
    assertBlocked('"tee" /dev/sda1', "block-device");
    assertBlocked("'tee' /tmp/wi873-a /dev/sda1", "block-device");
    assertBlocked("\\tee /dev/sda1", "block-device");
    assertBlocked('"cp" /tmp/wi873-a /dev/sda1', "block-device");
    // find -delete and find -exec.
    assertBlocked('"find" /app -name x -delete', "deletion outside");
    assertBlocked('"find" /app -name x -exec rm {} \\;', "deletion outside");
    assertBlocked("'find' /app -name x -delete", "deletion outside");
    // xargs over an unverifiable input set.
    assertBlocked('"xargs" rm -rf', "cannot verify");
    // rsync --delete.
    assertBlocked('"rsync" -a --delete /tmp/wi873-e/ /app/', "deletion outside");
    // Interpreter one-liner deletion, quoted verb and quoted operand.
    assertBlocked('"perl" -e \'unlink("/etc/passwd")\'', "deletion outside");
    assertBlocked('"python3" -c "import shutil;shutil.rmtree(\'/app/x\')"', "deletion outside");
    // Decoded pipe: the decode stage verb quoted.
    assertBlocked('echo aGVsbG8K | "base64" -d | bash', "decoded");
    // The same fixes stay ordinary work when they target a temp root, so the
    // word view is not denying on the quoting alone.
    assertAllowed('"tee" /tmp/wi873.out');
    assertAllowed('"find" /tmp/wi873 -name x -delete');
    assertAllowed('"perl" -e \'unlink("/tmp/wi873-a")\'');
    // A quoted character inside an argument (not on the verb) was already
    // read by the raw spellings; it must stay that way.
    assertAllowed("tee '/tmp/wi873-a b'");
})

test("empty quote spans cannot hide a raw-shape verb or path (ALV-1)", () => {
  assertBlocked('""tee /dev/sda1', "block-device")
  assertBlocked("tee /dev/s''da1", "block-device")
  assertAllowed('""tee /dev/null')
})

test("Bash locale-quoted literals are checked by the raw-shape rules (ALV-2)", () => {
  assertBlocked('$"tee" /dev/sda1', "block-device")
  assertBlocked('$""tee /dev/sda1', "block-device")
  assertAllowed('$"tee" /dev/null')
})

test("the raw-shape view retains an explicit empty argument (ALV-1)", async () => {
  const { shellWordLevelView } = await guardSyntax()
  assert.equal(shellWordLevelView(`fixture ''""word w''o""rd`), "fixture word word")
  assert.equal(shellWordLevelView(`fixture -S "" ''"" $""`), 'fixture -S "" "" ""')
})

test("locale quote normalization leaves other dollar signs literal (ALV-2)", async () => {
  const { shellWordLevelView } = await guardSyntax()
  assert.equal(shellWordLevelView('fixture $$"word"'), "fixture $$word")
  assert.equal(shellWordLevelView('fixture \'$"word"\''), 'fixture \'$"word"\'')
})

test("a shell body runs the full rule set, not the listener rule alone (WI#874)", () => {
  // checkListeners recursed into the `bash -c` body with the listener rule
  // only, so the raw-shape family and checkRm never saw the text bash runs.
  // Each row below is the item's measured ALLOW set at master; the unwrapped
  // spelling beside it already denied.
  assertBlocked('bash -c "tee /dev/sda1"', "block-device")
  assertBlocked('sh -c "cp /tmp/wi874-a /dev/sda1"', "block-device")
  assertBlocked('bash -c "\\"tee\\" /dev/sda1"', "block-device")
  // find/xargs/rsync deletion inside a body.
  assertBlocked(`bash -c "find /app -name '*.o' -delete"`, "deletion outside")
  assertBlocked("bash -c 'xargs rm -rf'", "cannot verify")
  assertBlocked("bash -c 'rsync -a --delete /tmp/wi874-e/ /app/'", "deletion outside")
  // Interpreter deletion inside a body.
  assertBlocked(`bash -c 'perl -e "unlink(\\"/etc/passwd\\")"'`, "deletion outside")
  // Decoded pipe into a shell inside a body.
  assertBlocked("bash -c 'echo aGVsbG8K | base64 -d | bash'", "decoded")
  // A deletion the rm rule reads inside a body, and the protected-rename rule.
  assertBlocked('bash -c "rm -rf /app/hooks"', "deletion outside")
  assertBlocked("bash -c 'mv /app/hooks /tmp/hooks'", "protected tree")
  // The same bodies stay ordinary work.
  assertAllowed('bash -c "echo hi"')
  assertAllowed("bash -c 'cargo check -j18'")
  assertAllowed("bash -c 'rm -rf /tmp/wi874-build'")
  assertAllowed(`bash -c "find /tmp/wi874 -name '*.o' -delete"`)
  assertAllowed("bash -c 'rsync -a /tmp/wi874-e/ /tmp/wi874-f/'")
  assertAllowed("bash -c 'tee /tmp/wi874.log'")
  assertAllowed("bash -c 'cp /tmp/wi874-a /tmp/wi874-b'")
  // A quoted mention stays data, as at top level.
  assertAllowed(`bash -c "grep -rn 'find /app -delete' docs/"`)
})

test("every launcher that runs a shell body gets the body rules (WI#874)", () => {
  // `script -c` and `eval` run their string the way `bash -c` runs its body,
  // and the option walk that finds the body is the same one WI#869 fixed.
  assertBlocked("script -c 'tee /dev/sda1'", "block-device")
  assertBlocked("script --command 'tee /dev/sda1'", "block-device")
  assertBlocked("script -qc 'tee /dev/sda1'", "block-device")
  assertBlocked("eval 'tee /dev/sda1'", "block-device")
  assertBlocked("eval 'find /app -delete'", "deletion outside")
  // A nested body keeps the budget and still denies.
  assertBlocked(`bash -c 'bash -c "tee /dev/sda1"'`, "block-device")
  assertAllowed("script -c 'echo hi'")
  assertAllowed("eval 'cargo check -j18'")
})

test("an env -S command line gets the body rules (WI#874)", () => {
  // `env -S` is one shell word but a command line to env, so a device write
  // or a deletion inside it must read as the unwrapped spelling does.
  assertBlocked('env -S "tee /dev/sda1"', "block-device")
  assertBlocked('env -S "find /app -delete"', "deletion outside")
  assertBlocked('env -S "cp /tmp/wi874-a /dev/sda1"', "block-device")
  assertAllowed('env -S "tee /tmp/wi874.log"')
  assertAllowed('env -S "cargo check -j18"')
  assertAllowed(`env -S "grep -rn 'kimi server' ."`)
})

test("a launcher that runs a quoted string through a shell gets the body rules (WI#887)", () => {
  // `flock -c`, `watch`, `su -c` and GNU `parallel` hand their string to a
  // shell with no shell word in the command, so the string is one word to the
  // shell and neither the raw-shape family nor the listener rule saw a
  // command in it. Every row of the item's table denies, with the unwrapped
  // spelling it matches.
  assertBlocked('flock /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertBlocked('flock /tmp/wi887.l --command "tee /dev/sda1"', "block-device")
  assertBlocked('flock /tmp/wi887.l -c "find /app -name x -delete"', "deletion outside")
  assertBlocked('flock /tmp/wi887.l -c "kimi server"', "kimi service mode")
  assertBlocked('flock /tmp/wi887.l -c "nc -l 9000"', "listener started from a task")
  assertBlocked('flock /tmp/wi887.l -c "python3 -m http.server 8080"', "listener started from a task")
  assertBlocked('watch -n1 "tee /dev/sda1"', "block-device")
  assertBlocked('watch "find /app -name x -delete"', "deletion outside")
  assertBlocked('watch -n1 "kimi server"', "kimi service mode")
  assertBlocked('watch "nc -l 9000"', "listener started from a task")
  assertBlocked('su -c "tee /dev/sda1"', "block-device")
  assertBlocked('su kimi -c "tee /dev/sda1"', "block-device")
  assertBlocked('su -c "kimi server"', "kimi service mode")
  assertBlocked('su -c "nc -l 9000"', "listener started from a task")
  assertBlocked('parallel ::: "tee /dev/sda1"', "block-device")
  assertBlocked('parallel ::: "kimi server"', "kimi service mode")
  // The rest of the body rule set reaches the same strings, not just the
  // listener rule: the protected rename, the interpreter deletion and the
  // decoded pipe all read inside the launcher's string (WI#874).
  assertBlocked('flock /tmp/wi887.l -c "mv /app/hooks /tmp/hooks"', "protected tree")
  assertBlocked(`watch 'perl -e "unlink(\\"/etc/passwd\\")"'`, "deletion outside")
  assertBlocked("su -c 'echo aGVsbG8K | base64 -d | bash'", "decoded")
  assertBlocked('parallel ::: "rsync -a --delete /tmp/wi887-e/ /app/"', "deletion outside")
  // The unwrapped spellings the item measured as controls keep their verdicts,
  // and an `rm` behind a launcher already denied: the body rule set reads it.
  assertBlocked("flock /tmp/wi887.l tee /dev/sda1", "block-device")
  assertBlocked("flock /tmp/wi887.l kimi server", "kimi service mode")
  assertBlocked("watch tee /dev/sda1", "block-device")
  assertBlocked('flock /tmp/wi887.l -c "rm -rf /home/kimi/x"', "deletion outside")
  assertBlocked('watch "rm -rf /home/kimi/x"', "deletion outside")
  assertBlocked('su -c "rm -rf /home/kimi/x"', "deletion outside")
  assertBlocked('parallel ::: "rm -rf /home/kimi/x"', "deletion outside")
  // Ordinary uses keep passing (the item's property 2), in every spelling
  // each launcher accepts.
  assertAllowed("flock /tmp/wi887-build.lock make -j8")
  assertAllowed('flock /tmp/wi887.l -c "cargo build"')
  assertAllowed('flock -n /tmp/wi887.l -c "cargo build"')
  assertAllowed('watch -n5 "git status"')
  assertAllowed("watch -n5 git status")
  assertAllowed('su kimi -c "cargo check"')
  assertAllowed('su -c "cargo check"')
  assertAllowed('parallel ::: "cargo check" "cargo test"')
  assertAllowed("parallel -j4 ::: ls wc")
  // A `-c` that belongs to another command is not a launcher body.
  assertAllowed('git commit -c "tee /dev/sda1"')
  assertAllowed('grep -c "kimi server" file')
  assertAllowed('grep -rn "flock -c \\"kimi server\\"" docs/')
})

test("a launcher body is read in the spelling the launcher itself reads (WI#887)", () => {
  // `flock` reads `-c` only after the lock file and runs the rest of the
  // command as a program, so `flock file make -c …` is an ordinary build.
  assertBlocked('flock -w 5 /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertBlocked('flock --timeout=5 /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertBlocked('flock -x /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertAllowed("flock /tmp/wi887.l make -c 4")
  // flock reads its options with getopt_long (AMK-1): the value letter of a
  // short cluster takes the rest of the word or the next one, and a long
  // option resolves by a unique prefix. flock 2.42.4 runs the `-c` body of
  // each of these spellings.
  for (const options of ["-nw 5", "-xw 5", "--time 5", "--wai 5", "--conf 1", "-nE 1"]) {
    assertBlocked(`flock ${options} /tmp/wi887.l -c "kimi server"`, "kimi service mode")
    assertBlocked(`flock ${options} /tmp/wi887.l -c "tee /dev/sda1"`, "block-device")
    assertBlocked(`flock ${options} /tmp/wi887.l -c "find /app -name x -delete"`, "deletion outside")
    assertAllowed(`flock ${options} /tmp/wi887.l -c "cargo build"`)
  }
  assertBlocked('flock -nw5 /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertBlocked('flock --time=5 -- /tmp/wi887.l -c "kimi server"', "kimi service mode")
  assertAllowed('flock -n /tmp/wi887.l -c "echo hi"')
  assertAllowed("flock -w 5 /tmp/wi887.l make")
  assertAllowed("flock --time 5 /tmp/wi887.l make -c 4")
  assertAllowed("flock -s /tmp/wi887.l cat f")
  // Doubt never allows: after an option word the walk cannot resolve (an
  // unknown letter or name, an ambiguous prefix such as `--n`, or a `-c`
  // before the file, which flock 2.42.4 refuses) every later word is a
  // possible body, and more of them than the reader checks is refused.
  assertBlocked('flock -Z 5 /tmp/wi887.l -c "tee /dev/sda1"', "block-device")
  assertBlocked('flock --bogus 5 /tmp/wi887.l -c "kimi server"', "kimi service mode")
  assertBlocked('flock --n 5 /tmp/wi887.l -c "find /app -name x -delete"', "deletion outside")
  assertBlocked('flock -nc "kimi server" /tmp/wi887.l', "kimi service mode")
  assertBlocked('flock -nc"tee /dev/sda1" /tmp/wi887.l', "block-device")
  assertBlocked('flock --comm "tee /dev/sda1" /tmp/wi887.l', "block-device")
  assertBlocked(`flock -Z /tmp/wi887.l ${"a ".repeat(70)}`, "cannot check the shell commands flock may run")
  // util-linux `su` permutes its words, so the user name may sit either side
  // of the option, and getopt takes an attached value.
  assertBlocked('su kimi -c "tee /dev/sda1"', "block-device")
  assertBlocked('su -lc "tee /dev/sda1"', "block-device")
  assertBlocked('su -c"tee /dev/sda1"', "block-device")
  assertBlocked('su --session-command "tee /dev/sda1"', "block-device")
  assertBlocked('su --command="tee /dev/sda1"', "block-device")
  assertBlocked('su -s /bin/bash -c "tee /dev/sda1"', "block-device")
  assertBlocked('su -s /bin/bash -lc "tee /dev/sda1"', "block-device")
  assertAllowed('su -s /bin/bash kimi -c "cargo check"')
  // procps `watch` joins every word from its command onward with spaces and
  // hands the line to `sh -c`; a later `-n1` is part of the command.
  assertBlocked('watch "tee /dev/sda1" -n1', "block-device")
  assertBlocked('watch -s /tmp/wi887 "kimi server"', "kimi service mode")
  assertBlocked('watch -- "tee /dev/sda1"', "block-device")
  assertBlocked('watch -d "nc -l 9000"', "listener started from a task")
  assertAllowed("watch -n 1 -d date")
  assertAllowed("watch -- date")
  // GNU `parallel` runs each `:::` argument as a command line, and its
  // template when no marker is given.
  assertBlocked('parallel "tee /dev/sda1"', "block-device")
  assertBlocked('parallel -j2 ::: "tee /dev/sda1"', "block-device")
  assertBlocked('parallel ::: "cargo build" "tee /dev/sda1"', "block-device")
  assertBlocked('parallel ::: "nc -l 9000"', "listener started from a task")
  assertBlocked('parallel ::: "python3 -m http.server 8080"', "listener started from a task")
  assertAllowed('parallel ::: "cargo check" "cargo test"')
  // A body nests under the same budget as any other shell body.
  assertBlocked(`flock /tmp/wi887.l -c "bash -c 'tee /dev/sda1'"`, "block-device")
  assertBlocked(`watch "flock /tmp/wi887.l -c 'kimi server'"`, "kimi service mode")
  assertBlocked(`bash -c "flock /tmp/wi887.l -c 'kimi server'"`, "kimi service mode")
  // A command line of launcher words stays inside the analysis deadline. Each
  // is one launcher per clause, so the reads are flat rather than nested.
  assertAllowed('flock /tmp/wi887.l -c "echo hi"; '.repeat(600).slice(0, 16_384))
  assertAllowed('flock -nw 5 /tmp/wi887.l -c "echo hi"; '.repeat(450).slice(0, 16_384))
  // One clause of flock words whose option walks overlap reads each word
  // once: every `--wai` takes the next `flock` as its value.
  assertAllowed("flock --wai ".repeat(1400).slice(0, 16_384))
  assertAllowed("watch -n1 date; ".repeat(1100).slice(0, 16_384))
  assertAllowed('su -c "echo hi"; '.repeat(1100).slice(0, 16_384))
  assertAllowed('parallel ::: "echo hi"; '.repeat(700).slice(0, 16_384))
})

test("git's own shell bodies get the body rules (WI#895)", () => {
  // `git submodule foreach <cmd>` and `git rebase --exec/-x <cmd>` hand the
  // operand to `sh -c`, but the guard had no submodule or rebase handling, so
  // a body carried by git was read by no rule. Every row below is the item's
  // measured ALLOW set at master `2e4e544e5`.
  assertBlocked("git submodule foreach 'kimi server'", "kimi service")
  assertBlocked("git submodule foreach 'python3 -m http.server 9000'", "listener")
  assertBlocked("git submodule foreach 'nc -l 9000'", "listener")
  assertBlocked("git submodule foreach 'tee /dev/sda1'", "block-device")
  assertBlocked("git rebase --exec 'tee /dev/sda1' HEAD", "block-device")
  assertBlocked("git rebase --exec='nc -l 9000' HEAD", "listener")
  assertBlocked("git rebase -x 'kimi server' HEAD", "kimi service")
  // The same bodies stay ordinary work.
  assertAllowed("git submodule foreach 'echo hi'")
  assertAllowed("git rebase -x 'cargo test' HEAD~1")
})

test("every spelling git accepts for an exec body is read (WI#895)", () => {
  // The body arrives attached (`-x<body>`, `--exec=<body>`), at the end of a
  // cluster (`-ix <body>`), behind an unambiguous long prefix (`--ex`,
  // `--exe`), or behind git's own leading options.
  assertBlocked("git rebase -x'nc -l 9000' HEAD", "listener")
  assertBlocked("git rebase -ix 'kimi server' HEAD", "kimi service")
  assertBlocked("git rebase --ex 'kimi server' HEAD", "kimi service")
  assertBlocked("git rebase --exe 'kimi server' HEAD", "kimi service")
  assertBlocked("git -C /tmp rebase -x 'kimi server' HEAD", "kimi service")
  assertBlocked("git submodule --quiet foreach 'tee /dev/sda1'", "block-device")
  assertBlocked("git submodule foreach --recursive 'nc -l 9000'", "listener")
  // A body is a command line, so the other body rules reach it too.
  assertBlocked("git rebase --exec 'rm -rf /app/hooks' HEAD", "deletion outside")
  assertBlocked("git submodule foreach 'find /app -delete'", "deletion outside")
  // git's own value options are stepped over, and `--no-exec` carries none.
  assertBlocked("git rebase -s recursive -x 'kimi server' HEAD", "kimi service")
  assertBlocked("git rebase -X theirs -x 'kimi server' HEAD", "kimi service")
  assertBlocked("git rebase --onto main -x 'kimi server' master", "kimi service")
  assertAllowed("git rebase --no-exec 'kimi server' HEAD~1")
  // Ordinary rebase and submodule work keeps passing.
  assertAllowed("git rebase -i HEAD~3")
  assertAllowed("git rebase --onto main master")
  assertAllowed("git rebase --continue")
  assertAllowed("git rebase --empty=drop HEAD~1")
  assertAllowed("git submodule update --init --recursive")
  assertAllowed("git submodule status")
  // A quoted mention is data, as for every other body reader.
  assertAllowed("git commit -m 'fix git rebase -x kimi server'")
})

