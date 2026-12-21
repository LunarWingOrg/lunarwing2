#!/usr/bin/env python3
"""Changed-line panic policy for production Rust under `src/` and `crates/`.

Covered panic forms (only on lines the diff adds, outside test-only items):

* a direct `panic!(...)` macro call,
* `.unwrap()` and `.expect(...)`,
* `assert!`, `assert_eq!` and `assert_ne!`.

Not covered: `debug_assert*`, `unreachable!`, `todo!`, `unimplemented!`,
slice indexing, arithmetic overflow, and every form on a line the diff did
not add. Test items (`#[test]`, `#[tokio::test]`, `#[rstest]`,
`#[test_case]`, `#[cfg(test)]`, a `mod tests` body), `tests.rs` files and
cargo-fuzz targets stay excluded.

A covered call is exempt only when a `safety:` comment documents it: the
marker must open a comment (line, doc or block, any capitalisation) that is
on the call line, on a line its multiline expression continues from, or in
the comment block directly above that expression, and it must carry a
nonempty reason. A bare marker, a marker quoted inside a comment or a
string literal, and a comment belonging to an earlier statement do not
exempt anything.

The checker reads sources from the working tree, so an explicit `--head`
is only honoured when the checkout matches that revision; a mismatched
checkout is rejected with a diagnostic instead of reporting lines from the
wrong source.

Requires Python 3.10+ for PEP 604 union syntax such as `int | None`.
"""

import argparse
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass, field
from unittest import mock


PANIC_PATTERN = re.compile(
    r"\.(?:unwrap|expect)\(|(?<!_)assert(?:_eq|_ne)?!|(?<![A-Za-z0-9_])panic\s*!"
)
SAFETY_MARKER_PATTERN = re.compile(
    r"\s*(?://+|/\*+|\*+)\s*safety\s*:\s*(?P<reason>[^\n]*)",
    re.IGNORECASE,
)
REASON_PATTERN = re.compile(r"[A-Za-z0-9]")
STATEMENT_ENDINGS = (";", "{", "}")
PROJECT_ROOT = pathlib.Path(__file__).resolve().parents[1]
TEST_ATTR_PATTERN = re.compile(
    r"^\s*#\s*\[\s*(?:"
    r"test"
    r"|tokio::test(?:\s*\([^]]*\))?"
    r"|rstest(?:\s*\([^]]*\))?"
    r"|test_case(?:\s*\([^]]*\))?"
    r"|cfg\s*\([^]]*\btest\b[^]]*\)"
    r")\s*\]"
)
ITEM_PATTERN = re.compile(
    r"^\s*"
    r"(?:(?:pub(?:\([^)]*\))?|crate)\s+)?"
    r"(?:(?:async|unsafe|const)\s+)*"
    r"(fn|mod|struct|enum|trait|union|impl)\b"
    r"(?:\s+([A-Za-z_][A-Za-z0-9_]*))?"
)
MODULE_DECL_PATTERN = re.compile(
    r"(?P<attrs>(?:#\s*\[[^][\n]*\]\s*)*)"
    r"(?:\bpub(?:\s*\([^)]*\))?\s+)?"
    r"\bmod\s+(?:r#)?(?P<name>\w+)\s*(?P<end>[;{])"
)
POSITIVE_TEST_CFG = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\s*,[^()]*\))\s*\)\s*\]"
)
INDIRECT_MODULE_PATTERN = re.compile(r"\binclude\s*!|#\s*!?\s*\[\s*(?:cfg_attr\s*\([^]]*)?\bpath\s*=")
LITERAL_PATH = re.compile(r'\s*"([^"\\]+)"')
MANIFEST_INCLUDE = re.compile(
    r'\s*\(\s*concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,'
    r'\s*"([^"\\]+)"\s*,?\s*\)\s*\)'
)
CRATE_ROOT_NAMES = ("lib.rs", "main.rs")


@dataclass
class LexerState:
    block_comment_depth: int = 0
    in_string: bool = False
    string_escape: bool = False
    in_char: bool = False
    char_escape: bool = False
    raw_string_hashes: int | None = None


def run_git(*args: str) -> str:
    result = subprocess.run(
        ["git", *args],
        check=True,
        capture_output=True,
        text=True,
        cwd=PROJECT_ROOT,
    )
    return result.stdout


def lex_line(line: str, state: LexerState) -> tuple[str, list[str]]:
    """Return the `(code, comments)` views of one line, advancing `state`.

    `code` blanks comment, string and char-literal contents so brace
    counting and pattern matching never see literals. `comments` holds one
    entry per comment segment that touches this line, each starting with its
    opening delimiter (`//`, `/*`) or with the text of a block comment
    continued from an earlier line, so a marker inside a string literal is
    never mistaken for a comment.
    """
    chars = list(line)
    out = [" "] * len(chars)
    comments: list[str] = [""] if state.block_comment_depth else []
    i = 0

    while i < len(chars):
        ch = chars[i]
        nxt = chars[i + 1] if i + 1 < len(chars) else ""

        if state.block_comment_depth:
            if ch == "/" and nxt == "*":
                state.block_comment_depth += 1
                comments[-1] += ch + nxt
                i += 2
                continue
            if ch == "*" and nxt == "/":
                state.block_comment_depth -= 1
                comments[-1] += ch + nxt
                i += 2
                continue
            comments[-1] += ch
            i += 1
            continue

        if state.raw_string_hashes is not None:
            if ch == '"':
                hashes = 0
                j = i + 1
                while j < len(chars) and chars[j] == "#":
                    hashes += 1
                    j += 1
                if hashes == state.raw_string_hashes:
                    state.raw_string_hashes = None
                    i = j
                    continue
            i += 1
            continue

        if state.in_string:
            if state.string_escape:
                state.string_escape = False
            elif ch == "\\":
                state.string_escape = True
            elif ch == '"':
                state.in_string = False
            i += 1
            continue

        if state.in_char:
            if state.char_escape:
                state.char_escape = False
            elif ch == "\\":
                state.char_escape = True
            elif ch == "'":
                state.in_char = False
            i += 1
            continue

        if ch == "/" and nxt == "/":
            comments.append("//" + "".join(chars[i + 2:]))
            break
        if ch == "/" and nxt == "*":
            state.block_comment_depth += 1
            comments.append(ch + nxt)
            i += 2
            continue
        if ch == "r":
            j = i + 1
            while j < len(chars) and chars[j] == "#":
                j += 1
            if j < len(chars) and chars[j] == '"':
                state.raw_string_hashes = j - i - 1
                i = j + 1
                continue
        if ch == '"':
            state.in_string = True
            i += 1
            continue
        if ch == "'":
            # Distinguish char literals (`'a'`) from lifetimes (`'a`): a
            # lifetime is `'` + identifier start where the following char is
            # not a closing quote. Treating lifetimes as char literals masked
            # code after them (false negatives) and desynced the lexer.
            if i + 2 < len(chars) and chars[i + 1] != "'" and chars[i + 2] == "'":
                # Char literal like 'a' or '\'' (escape handled below).
                if chars[i + 1] == "\\":
                    # The opening quote and the backslash are consumed, so the
                    # next char is the escaped content: re-enter with the
                    # escape pending. Entering with char_escape=False lets the
                    # closing quote of '\'' be swallowed as content (and the
                    # content quote terminate the literal early), desyncing
                    # every later string/char boundary in the file.
                    state.in_char = True
                    state.char_escape = True
                    i += 2
                    continue
                i += 3
                continue
            if i + 3 < len(chars) and chars[i + 1] == "\\" and chars[i + 3] == "'":
                # Escaped char literal like '\n' or '\\'. Same rule: the
                # backslash is already consumed, so resume with the escape
                # pending — otherwise the second backslash of '\\' starts a
                # new escape, the closing quote is eaten as escaped content,
                # and the lexer stays in_char until the next quote,
                # desyncing string state for the rest of the file (this hid
                # the `mod tests` boundary in orchestrator/harness.rs).
                state.in_char = True
                state.char_escape = True
                i += 2
                continue
            if i + 1 < len(chars) and (chars[i + 1].isalnum() or chars[i + 1] == "_"):
                # Lifetime like 'a or 'callback: leave the quote and the label
                # visible in the code so a lifetime-delineated type never
                # hides a following struct body — swallowing the quote as an
                # unterminated char literal used to desync the brace count.
                out[i] = ch
                i += 1
                continue
            # Any other quote (e.g. a stray apostrophe in a macro or a
            # mismatched closer) cannot be classified without a full parser.
            # Emit it and move on rather than entering a char-literal state
            # that would swallow the rest of the file.
            out[i] = ch
            i += 1
            continue

        out[i] = ch
        i += 1

    return "".join(out), comments


def sanitize_line(line: str, state: LexerState) -> str:
    """The code-only view of `line` (comments, strings and char literals blanked)."""
    return lex_line(line, state)[0]


def has_safety_reason(comment: str) -> bool:
    """True when one comment segment opens with a `safety:` marker that
    carries a nonempty reason.

    An empty marker (`// safety:`, `/* safety: */`) documents nothing, so it
    does not exempt anything; the reason needs at least one alphanumeric
    character. The marker must open the comment, so a marker merely quoted
    inside a comment is not a safety explanation.
    """
    match = SAFETY_MARKER_PATTERN.match(comment)
    if match is None:
        return False
    return REASON_PATTERN.search(match["reason"].replace("*/", " ")) is not None


def statement_start(codes: list[str], raw_lines: list[str], line_no: int) -> int:
    """1-based first line of the statement that contains `line_no`.

    A blank line or a line whose code ends a statement (`;`, `{`, `}`) stops
    the walk, so a comment belonging to an earlier statement is never
    attributed to this call. A comment-only line inside a multiline
    expression stays part of the statement.
    """
    index = line_no
    while index > 1:
        previous_raw = raw_lines[index - 2]
        previous_code = codes[index - 2].strip()
        if not previous_raw.strip():
            break
        if previous_code.endswith(STATEMENT_ENDINGS):
            break
        index -= 1
    return index


def safety_reason_for_call(
    raw_lines: list[str], codes: list[str], comments: list[list[str]], line_no: int
) -> bool:
    """Whether a nonempty safety reason documents the call on `line_no`.

    Accepted placements: on the call line itself, on another line of the same
    (possibly multiline) statement, or in the comment block directly above
    that statement with no blank line in between.
    """
    start = statement_start(codes, raw_lines, line_no)
    return any(
        has_safety_reason(segment)
        for index in range(start, line_no + 1)
        for segment in comments[index - 1]
    )


def is_test_item(line: str, pending_test_attr: bool) -> tuple[bool, bool]:
    match = ITEM_PATTERN.match(line)
    if not match:
        return False, False

    kind, name = match.groups()
    named_tests_module = kind == "mod" and name == "tests"
    return True, pending_test_attr or named_tests_module


def brace_based_panic_scan(lines: list[str]) -> set[int]:
    """Fallback line ranges for parse-sensitive guards that cannot classify
    source structure reliably. Returns line numbers (1-based) inside the body
    of a test attribute (`#[test]`, `#[cfg(test)]`, `#[tokio::test]`, …) —
    matching the production/test boundary the checker enforces.

    Whenever a test attribute is seen, the first following line containing
    `{` opens the body; the body extends until its closing `}` balances the
    brace count. A bare `mod tests {` counts as a body opener even without a
    test attribute, so wrapped test modules stay unmarked for panics.
    """
    marked_lines: set[int] = set()
    lexer = LexerState()
    depth = 0
    pending_attr = False

    for line_no, raw in enumerate(lines, start=1):
        code = sanitize_line(raw, lexer)
        stripped = code.strip()

        if depth > 0:
            marked_lines.add(line_no)
            depth += code.count("{") - code.count("}")
            if depth <= 0:
                depth = 0
            continue

        if TEST_ATTR_PATTERN.match(stripped):
            pending_attr = True
            continue

        if pending_attr:
            pending_attr = False
            if "{" in code:
                depth = 1
                marked_lines.add(line_no)
                continue
            if stripped and stripped.endswith(";"):
                continue
            pending_attr = True
            continue

        if "{" in code and re.match(r"^\s*mod\s+tests\b", stripped):
            depth = 1
            marked_lines.add(line_no)

    return marked_lines


def line_test_contexts(lines: list[str]) -> list[bool]:
    contexts = [False] * len(lines)
    lexer = LexerState()
    block_stack: list[bool] = []
    pending_test_attr = False
    pending_block_context: bool | None = None

    for idx, raw in enumerate(lines):
        code = sanitize_line(raw, lexer)
        stripped = code.strip()
        current_context = block_stack[-1] if block_stack else False

        if TEST_ATTR_PATTERN.match(stripped):
            pending_test_attr = True

        item_found, item_is_test = is_test_item(code, pending_test_attr)
        if item_found:
            pending_block_context = item_is_test or current_context
            pending_test_attr = False
        elif stripped and not stripped.startswith("#[") and pending_test_attr:
            pending_test_attr = False

        contexts[idx] = current_context or bool(pending_block_context)

        for ch in code:
            if ch == "{":
                if pending_block_context is not None:
                    block_stack.append(pending_block_context)
                    pending_block_context = None
                else:
                    block_stack.append(block_stack[-1] if block_stack else False)
            elif ch == "}" and block_stack:
                block_stack.pop()

        if stripped.endswith(";"):
            pending_block_context = None

    return contexts


def changed_rust_files(base: str, head: str) -> list[pathlib.Path]:
    return changed_files_between(base, head)


def added_lines_for_file(base: str, head: str, path: pathlib.Path) -> set[int]:
    diff = run_git("diff", "--unified=0", f"{base}...{head}", "--", str(path))
    added: set[int] = set()
    current_line = 0

    for line in diff.splitlines():
        if line.startswith("@@"):
            match = re.search(r"\+(\d+)(?:,(\d+))?", line)
            if not match:
                continue
            current_line = int(match.group(1))
            continue
        if line.startswith("+++ ") or line.startswith("--- "):
            continue
        if line.startswith("+"):
            added.add(current_line)
            current_line += 1
        elif line.startswith("-"):
            continue
        else:
            current_line += 1

    return added


def is_fuzz_target_path(path: pathlib.Path) -> bool:
    # cargo-fuzz targets (<crate>/fuzz/fuzz_targets/*.rs) are test-only
    # harnesses built by a separate fuzzing workspace and never linked into
    # production binaries; asserting invariants is their entire purpose.
    parts = path.parts
    return any(
        parts[i] == "fuzz" and parts[i + 1] == "fuzz_targets"
        for i in range(len(parts) - 1)
    )


def is_test_only_path(path: pathlib.Path) -> bool:
    return is_fuzz_target_path(path) or path.name == "tests.rs"


@dataclass
class ModuleIndex:
    declarations: dict[pathlib.Path, dict[str, set[bool]] | None] = field(default_factory=dict)
    aliases: dict[pathlib.Path, set[str] | None] = field(default_factory=dict)


def module_code(text: str) -> str:
    lexer = LexerState()
    return "\n".join(lex_line(line, lexer)[0] for line in text.split("\n"))


def lex_file(text: str) -> tuple[list[str], list[str], list[list[str]]]:
    """Split `text` into `(raw_lines, code_lines, comment_segments_per_line)`."""
    raw_lines = text.splitlines()
    lexer = LexerState()
    views = [lex_line(line, lexer) for line in raw_lines]
    return raw_lines, [code for code, _ in views], [comment for _, comment in views]


def indirect_module_names(src: pathlib.Path) -> set[str] | None:
    """A sibling can re-use an otherwise gated module in production.

    Over-approximate aliases by basename, including aliases of ancestors.
    An unresolved expression disables exemptions for this source tree.
    """
    names: set[str] = set()
    for source in src.rglob("*.rs"):
        text = source.read_text(encoding="utf-8")
        # Cheap prefilter before lexing large files. '/' can start a comment
        # between tokens. Only accept simple literal paths, never guess escapes.
        if not re.search(r'\binclude\s*(?:!|/)|\bpath\s*(?:/|=\s*(?:r?#*"|/))', text):
            continue
        for match in INDIRECT_MODULE_PATTERN.finditer(module_code(text)):
            rest = text[match.end():]
            if match[0].endswith("!"):
                path = re.match(r'\s*[(\[{]\s*"([^"\\]+)"\s*,?\s*[)\]}]', rest)
                if not path:
                    path = MANIFEST_INCLUDE.match(rest)
            else:
                path = LITERAL_PATH.match(rest)
            if not path:
                return None
            names.add(pathlib.PurePosixPath(path[1]).name)
    return names


def module_gates(parent: pathlib.Path) -> dict[str, set[bool]] | None:
    """Direct child declarations, or None when normal file lookup is unsafe."""
    code = module_code(parent.read_text(encoding="utf-8"))
    if INDIRECT_MODULE_PATTERN.search(code):
        return None

    gates: dict[str, set[bool]] = {}
    for match in MODULE_DECL_PATTERN.finditer(code):
        # Only a positive attribute bound to this external item is
        # evidence. Never promote a nested item, macro body or inline module.
        name = match["name"]
        if match["end"] == "{" or any(
            code.count(left, 0, match.start()) != code.count(right, 0, match.start())
            for left, right in ("{}", "()", "[]")
        ):
            gates[name] = {True, False}
        else:
            gates.setdefault(name, set()).add(bool(POSITIVE_TEST_CFG.search(match["attrs"])))
    return gates


def is_cfg_test_module_path(
    path: pathlib.Path,
    cache: ModuleIndex | None = None,
) -> bool:
    """Follow ordinary module files from both crate roots, requiring a
    positive test gate and an unambiguous path all the way to the child."""
    path = PROJECT_ROOT / path
    if not path.is_relative_to(PROJECT_ROOT):
        return False
    src = next((p for p in path.parents if p.name == "src"), None)
    if src is None or not src.is_relative_to(PROJECT_ROOT):
        return False
    parts = path.relative_to(src).with_suffix("").parts
    if parts[-1] == "mod":
        parts = parts[:-1]
    if not parts or parts[0] in {"bin", "lib", "main"}:
        return False

    if cache is None:
        cache = ModuleIndex()
    parents = [src / name for name in CRATE_ROOT_NAMES if (src / name).is_file()]
    directory = src
    test_only = False
    chain = []
    for name in parts:
        gates: set[bool] = set()
        for parent in parents:
            if parent not in cache.declarations:
                cache.declarations[parent] = module_gates(parent)
            declarations = cache.declarations[parent]
            if declarations is None:
                return False
            gates.update(declarations.get(name, set()))
        if len(gates) != 1:
            return False
        test_only |= True in gates
        directory = directory / name
        candidates = (directory.with_suffix(".rs"), directory / "mod.rs")
        parents = [p for p in candidates if p.is_file()]
        if len(parents) != 1:
            return False
        chain.append(parents[0].name)
    if parents[0] != path:
        return False
    if not test_only:
        # Only accept a leading inner gate, never one inside an inline item.
        first = module_code(path.read_text(encoding="utf-8")).lstrip()
        if not first.startswith("#!") or not POSITIVE_TEST_CFG.match("#" + first[2:]):
            return False
    if src not in cache.aliases:
        cache.aliases[src] = indirect_module_names(src)
    aliases = cache.aliases[src]
    return aliases is not None and aliases.isdisjoint(chain)


class CheckoutMismatchError(RuntimeError):
    """The working tree does not hold the revision that was requested."""


def changed_files_between(base: str, head: str) -> list[pathlib.Path]:
    """Rust paths under `src/` and `crates/` that differ between two revisions."""
    output = run_git(
        "diff",
        "--name-only",
        "--relative",
        f"{base}...{head}",
        "--",
        "src",
        "crates",
    )
    files = []
    for line in output.splitlines():
        if line.endswith(".rs") and (line.startswith("src/") or line.startswith("crates/")):
            files.append(pathlib.Path(line))
    return files


def working_tree_paths() -> list[pathlib.Path]:
    """Rust paths under `src/` and `crates/` the working tree does not hold at HEAD."""
    output = run_git("diff", "--name-only", "--relative", "HEAD", "--", "src", "crates")
    return [pathlib.Path(line) for line in output.splitlines() if line]


def verify_head_revision(head: str) -> str:
    """Resolve `head` to a commit, or fail with a clear diagnostic."""
    try:
        return run_git("rev-parse", "--verify", f"{head}^{{commit}}").strip()
    except subprocess.CalledProcessError as error:
        raise CheckoutMismatchError(
            f"cannot resolve --head {head!r} to a commit in this repository"
        ) from error


def verify_checkout_matches_head(head: str, changed: list[pathlib.Path]) -> None:
    """Reject a checkout that does not hold the requested `head` revision.

    The diff positions come from `base...head`, but sources are read from the
    working tree. When the checkout is at another revision — or carries
    uncommitted edits to a file the diff touches — the checker would report a
    diagnosis for lines that are absent from the requested revision.
    """
    head_commit = verify_head_revision(head)
    current = run_git("rev-parse", "HEAD").strip()
    if head_commit != current:
        raise CheckoutMismatchError(
            f"--head {head!r} is {head_commit} but the checkout is at {current}; "
            f"check out {head_commit} (or pass --head HEAD) so the sources match the diff"
        )
    dirty = sorted(str(path) for path in working_tree_paths() if path in set(changed))
    if dirty:
        raise CheckoutMismatchError(
            f"the working tree has uncommitted changes in files --head {head!r} "
            f"touches ({', '.join(dirty)}); commit or stash them so the sources "
            "match the diff"
        )


def file_violations(
    path: pathlib.Path, added_lines: set[int], text: str
) -> list[tuple[str, int, str]]:
    """Covered panic forms on `added_lines` of one production source."""
    lines, sanitized, comments = lex_file(text)
    contexts = line_test_contexts(lines)
    test_context_lines = brace_based_panic_scan(lines)
    violations: list[tuple[str, int, str]] = []

    for line_no in sorted(added_lines):
        if line_no < 1 or line_no > len(lines):
            continue
        if contexts[line_no - 1] or line_no in test_context_lines:
            continue
        if safety_reason_for_call(lines, sanitized, comments, line_no):
            continue
        if PANIC_PATTERN.search(sanitized[line_no - 1]):
            violations.append((str(path), line_no, lines[line_no - 1].rstrip()))

    return violations


def collect_violations(
    base: str, head: str, enforce_head: bool = False
) -> list[tuple[str, int, str]]:
    violations: list[tuple[str, int, str]] = []
    module_cache = ModuleIndex()

    if enforce_head:
        verify_head_revision(head)
    changed_files = changed_rust_files(base, head)
    if enforce_head:
        verify_checkout_matches_head(head, changed_files)

    for path in changed_files:
        if is_test_only_path(path):
            continue
        source_path = PROJECT_ROOT / path
        if not source_path.exists():
            continue
        added_lines = added_lines_for_file(base, head, path)
        if not added_lines or is_cfg_test_module_path(source_path, module_cache):
            continue

        violations.extend(
            file_violations(path, added_lines, source_path.read_text(encoding="utf-8"))
        )

    return violations


def report(violations: list[tuple[str, int, str]]) -> int:
    if not violations:
        print("OK: No panic-inducing calls in changed production code.")
        return 0

    print("::error::Found panic-style calls outside test-only Rust code.")
    print("Production code must use proper error handling instead of panicking.")
    print("Covered forms: panic!(..), .unwrap(), .expect(..), assert!,")
    print("assert_eq!(..) and assert_ne!(..) on lines the diff adds.")
    print("An invariant that cannot fail needs a safety comment with a nonempty")
    print("reason: '// safety: <reason>' on the call line, on another line of the")
    print("same statement, or in the comment block directly above it.")
    print("")
    for path, line_no, line in violations[:20]:
        print(f"{path}:{line_no}: {line}")
    print("")
    print(f"Total: {len(violations)} violation(s)")
    return 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base")
    parser.add_argument("--head", required=False, default="HEAD")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CheckNoPanicsTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if not args.base:
        parser.error("--base is required unless --self-test is used")

    try:
        violations = collect_violations(args.base, args.head, enforce_head=args.head != "HEAD")
    except CheckoutMismatchError as error:
        print(f"::error::panic-policy: {error}", file=sys.stderr)
        return 2
    return report(violations)


class CheckNoPanicsTests(unittest.TestCase):
    def test_collect_violations_reads_core_relative_paths(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            source = project_root / "src" / "example.rs"
            source.parent.mkdir()
            source.write_text('fn prod() { value.expect("boom"); }\n', encoding="utf-8")

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[pathlib.Path("src/example.rs")],
                ),
                mock.patch(f"{__name__}.added_lines_for_file", return_value={1}),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(
            violations,
            [("src/example.rs", 1, 'fn prod() { value.expect("boom"); }')],
        )

    def test_run_git_is_anchored_to_core_project(self) -> None:
        completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="")
        with mock.patch.object(subprocess, "run", return_value=completed) as run:
            run_git("status", "--short")

        run.assert_called_once_with(
            ["git", "status", "--short"],
            check=True,
            capture_output=True,
            text=True,
            cwd=PROJECT_ROOT,
        )

    def test_changed_files_are_relative_to_core_project(self) -> None:
        output = "src/agent.rs\ncrates/example/src/lib.rs\nic/src/wrong.rs\nREADME.md\n"
        with mock.patch(f"{__name__}.run_git", return_value=output) as run:
            files = changed_rust_files("base", "head")

        self.assertEqual(
            files,
            [pathlib.Path("src/agent.rs"), pathlib.Path("crates/example/src/lib.rs")],
        )
        run.assert_called_once_with(
            "diff",
            "--name-only",
            "--relative",
            "base...head",
            "--",
            "src",
            "crates",
        )

    def test_cfg_test_module_marks_inner_lines(self) -> None:
        lines = [
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    assert!(true);\n",
            "}\n",
            "fn prod() {\n",
            "    value.expect(\"boom\");\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertTrue(contexts[1])
        self.assertTrue(contexts[2])
        self.assertFalse(contexts[4])
        self.assertFalse(contexts[5])

    def test_test_function_marks_body_only(self) -> None:
        lines = [
            "#[test]\n",
            "fn it_works(\n",
            ") {\n",
            "    assert_eq!(2 + 2, 4);\n",
            "}\n",
            "fn prod() {\n",
            "    assert!(ready);\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertTrue(contexts[1])
        self.assertTrue(contexts[2])
        self.assertTrue(contexts[3])
        self.assertFalse(contexts[5])
        self.assertFalse(contexts[6])

    def test_proc_macro_test_attrs_mark_body_only(self) -> None:
        attrs = [
            "tokio::test",
            'tokio::test(flavor = "multi_thread", worker_threads = 4)',
            "rstest",
            "test_case(1, 2)",
            "cfg(all(test, unix))",
        ]

        for attr in attrs:
            with self.subTest(attr=attr):
                lines = [
                    f"#[{attr}]\n",
                    "fn it_works() {\n",
                    '    value.expect("allowed in test");\n',
                    "}\n",
                    "fn prod() {\n",
                    '    value.expect("boom");\n',
                    "}\n",
                ]

                contexts = line_test_contexts(lines)

                self.assertTrue(contexts[1])
                self.assertTrue(contexts[2])
                self.assertFalse(contexts[4])
                self.assertFalse(contexts[5])

    def test_named_tests_module_marks_context(self) -> None:
        lines = [
            "mod tests {\n",
            "    fn helper() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertTrue(all(contexts))

    def test_lifetime_before_test_module_does_not_mask_it(self) -> None:
        # A lifetime in production code (e.g. a struct with `'a`) must not be
        # lexed as an unterminated char literal, which used to desync the
        # lexer and hide the `#[cfg(test)] mod tests` boundary — flagging
        # test-only asserts as production panics.
        lines = [
            "struct SidecarRequest<'a> {\n",
            "    audio: &'a str,\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn it_works() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertFalse(any(contexts[:4]))
        self.assertTrue(all(contexts[4:]))

    def test_stray_quote_does_not_swallow_following_code(self) -> None:
        # A quote the lexer cannot classify (e.g. a stray apostrophe in a
        # macro argument) must not open an unterminated char-literal state:
        # that used to swallow every following line, desyncing the brace
        # count so test bodies were flagged as production panics.
        lines = [
            "macro_rules! odd { ($x:expr) => { $x } }\n",
            "odd!(');\n",
            "#[test]\n",
            "fn it_works() {\n",
            "    assert!(true);\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertTrue(contexts[3])
        self.assertTrue(contexts[4])

    def test_escaped_backslash_char_does_not_desync_lexer(self) -> None:
        # A char literal whose escaped content is itself a backslash ('\\')
        # enters in_char with the escape already consumed; without the
        # pending-escape state the closing quote was eaten as content and the
        # next quote ended the "literal", desyncing string state for the rest
        # of the file and hiding the `mod tests` boundary (MR !1510 review).
        lines = [
            "fn validate(path: &str) -> bool {\n",
            "    path.split(['/', '\\\\']).count() > 1\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn it_works() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertFalse(any(contexts[:4]))
        self.assertTrue(all(contexts[4:]))

    def test_escaped_quote_char_does_not_desync_lexer(self) -> None:
        # '\'' likewise resumes on the escaped quote with the escape pending;
        # otherwise the content quote closes the literal early and the real
        # closing quote opens a phantom one.
        lines = [
            "fn is_quoted(ch: char) -> bool {\n",
            "    ch == '\\''\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "}\n",
        ]

        contexts = line_test_contexts(lines)

        self.assertFalse(any(contexts[:4]))
        self.assertTrue(all(contexts[4:]))

    def test_brace_scan_marks_test_attribute_bodies(self) -> None:
        lines = [
            "#[test]\n",
            "fn it_works() {\n",
            "    assert!(true);\n",
            "}\n",
            "fn prod() {\n",
            '    value.expect("boom");\n',
            "}\n",
        ]

        marked = brace_based_panic_scan(lines)

        self.assertEqual(marked, {2, 3, 4})

    def test_brace_scan_marks_nested_test_bodies(self) -> None:
        lines = [
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn it_works() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
            "fn prod() {\n",
            '    value.expect("boom");\n',
            "}\n",
        ]

        marked = brace_based_panic_scan(lines)

        self.assertEqual(marked, {2, 3, 4, 5, 6, 7})

    def test_brace_scan_marks_bare_tests_module(self) -> None:
        lines = [
            "mod tests {\n",
            "    fn helper() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
            "fn prod() {\n",
            '    value.expect("boom");\n',
            "}\n",
        ]

        marked = brace_based_panic_scan(lines)

        self.assertEqual(marked, {1, 2, 3, 4, 5})

    def test_collect_violations_uses_brace_scan_fallback(self) -> None:
        source_text = (
            "macro_rules! odd { ($x:expr) => { $x } }\n"
            "odd!(');\n"
            "#[test]\n"
            "fn it_works() {\n"
            "    assert!(true);\n"
            "}\n"
            "fn prod() {\n"
            '    value.expect("boom");\n'
            "}\n"
        )
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            source = project_root / "src" / "example.rs"
            source.parent.mkdir()
            source.write_text(source_text, encoding="utf-8")

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[pathlib.Path("src/example.rs")],
                ),
                mock.patch(
                    f"{__name__}.added_lines_for_file",
                    return_value={2, 4, 5, 8},
                ),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(
            violations,
            [("src/example.rs", 8, '    value.expect("boom");')],
        )

    def test_collect_violations_skips_fuzz_targets(self) -> None:
        # Fuzz targets are test-only harnesses (cargo-fuzz workspace, never
        # linked into production binaries): their asserts must not be flagged
        # even when an MR adds new ones (pipeline 5107 false failure).
        source_text = (
            "#![no_main]\n"
            "use libfuzzer_sys::fuzz_target;\n"
            'fuzz_target!(|data: &[u8]| {\n'
            "    assert!(data.len() <= 1024);\n"
            "});\n"
        )
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            source = (
                project_root
                / "crates"
                / "lunarwing_safety"
                / "fuzz"
                / "fuzz_targets"
                / "fuzz_example.rs"
            )
            source.parent.mkdir(parents=True)
            source.write_text(source_text, encoding="utf-8")

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[
                        pathlib.Path(
                            "crates/lunarwing_safety/fuzz/fuzz_targets/fuzz_example.rs"
                        )
                    ],
                ),
                mock.patch(f"{__name__}.added_lines_for_file", return_value={4}),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(violations, [])

    def test_tests_rs_files_are_test_only(self) -> None:
        self.assertTrue(
            is_test_only_path(pathlib.Path("src/channels/unix_socket_repl/tests.rs"))
        )
        self.assertFalse(
            is_test_only_path(pathlib.Path("src/channels/unix_socket_repl/mod.rs"))
        )

    def _write_gated_fixture(self, project_root: pathlib.Path) -> None:
        (project_root / "src" / "testing").mkdir(parents=True)
        (project_root / "src" / "lib.rs").write_text(
            "pub mod agent;\n\n#[cfg(test)]\npub mod testing;\n",
            encoding="utf-8",
        )
        (project_root / "src" / "testing" / "mod.rs").write_text(
            "pub mod group_chat_memory;\npub mod pairing_diagnostics;\n",
            encoding="utf-8",
        )
        (project_root / "src" / "testing" / "group_chat_memory.rs").write_text(
            "async fn seed_workspaces() {\n"
            '    workspace.write(path).await.expect("seed document");\n'
            "}\n",
            encoding="utf-8",
        )
        (project_root / "src" / "agent.rs").write_text(
            "pub fn helper() {\n"
            '    value.expect("production helper");\n'
            "}\n",
            encoding="utf-8",
        )
        (project_root / "src" / "agent").mkdir()
        (project_root / "src" / "agent" / "mod.rs").write_text(
            "pub mod group_chat_memory;\n",
            encoding="utf-8",
        )
        (project_root / "src" / "agent" / "group_chat_memory.rs").write_text(
            "pub fn prod() {\n"
            '    value.expect("production module");\n'
            "}\n",
            encoding="utf-8",
        )

    def test_cfg_test_module_declaration_is_inherited(self) -> None:
        # A module gated by `#[cfg(test)]` in its *parent* never compiles into
        # a production binary, but the declaration is not in the changed file:
        # without resolving the declaring parent the checker reported the
        # test-only subtree's `expect`/`assert!` as production panics. The
        # `// safety:` explanation on the line is not a substitute — it only
        # silences that one line.
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            self._write_gated_fixture(project_root)
            gated = project_root / "src" / "testing" / "group_chat_memory.rs"

            with mock.patch(f"{__name__}.PROJECT_ROOT", project_root):
                self.assertTrue(is_cfg_test_module_path(gated))

    def test_collect_violations_inherits_parent_cfg_test_gate(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            self._write_gated_fixture(project_root)

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[pathlib.Path("src/testing/group_chat_memory.rs")],
                ),
                mock.patch(f"{__name__}.added_lines_for_file", return_value={2}),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(violations, [])

    def test_external_module_gate_must_prove_test_only_ownership(self) -> None:
        bad_line = '    value.expect("check this site");'
        for declaration, other_root, exempt in (
            ("#[cfg(test)]\npub mod foo; // helper", "", True),
            ("#[cfg(test)] /* note */ pub(crate) mod foo;", "", True),
            ("#[cfg(test)]\n#[allow(dead_code)]\nmod foo;", "", True),
            ('#[cfg(all(test, feature = "libsql"))] mod foo;', "", True),
            ('#[cfg(all(not(test), feature = "std"))] mod foo;', "", False),
            ("#[cfg(not(test))]\nmod foo;", "", False),
            ('#[cfg(any(test, feature = "std"))]\nmod foo;', "", False),
            ("#[cfg(test)] pub mod bar {}\npub mod foo;", "", False),
            ("/* #[cfg(test)] */\nmod foo;", "", False),
            ('const S: &str = "#[cfg(test)]";\nmod foo;', "", False),
            ("#[cfg(test)] mod foo;", "pub mod\nfoo;", False),
            ("#[cfg(test)] mod foo;\n#[cfg(not(test))] mod foo;", "", False),
            ("#[cfg(test)] mod foo;", '#[path = "foo.rs"] mod other;', False),
        ):
            for filename in ("foo.rs", "foo/mod.rs"):
                with self.subTest(declaration=declaration, other=other_root, file=filename):
                    with tempfile.TemporaryDirectory() as directory:
                        root = pathlib.Path(directory)
                        path = pathlib.Path("src") / filename
                        (root / path).parent.mkdir(parents=True)
                        (root / "src/lib.rs").write_text(declaration, encoding="utf-8")
                        (root / "src/main.rs").write_text(other_root, encoding="utf-8")
                        (root / path).write_text(f"fn f() {{\n{bad_line}\n}}\n", encoding="utf-8")
                        with (
                            mock.patch(f"{__name__}.PROJECT_ROOT", root),
                            mock.patch(f"{__name__}.changed_rust_files", return_value=[path]),
                            mock.patch(f"{__name__}.added_lines_for_file", return_value={2}),
                        ):
                            violations = collect_violations("base", "head")
                        self.assertEqual(violations, [] if exempt else [(str(path), 2, bad_line)])

    def _checkout_fixture(self, directory: str) -> tuple[str, str]:
        """Build a repo whose head revision adds a panic and a missing file."""
        with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)):
            run_git("init", "-q")

            def snapshot() -> str:
                run_git("add", "src", "crates")
                tree = run_git("write-tree").strip()
                commit = run_git(
                    "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                    "commit-tree", tree, "-m", "fixture", *parents,
                ).strip()
                run_git("update-ref", "refs/heads/fixture", commit)
                run_git("checkout", "-q", "-B", "fixture", commit)
                return commit

            parents: list[str] = []
            src = PROJECT_ROOT / "src"
            src.mkdir(parents=True)
            (PROJECT_ROOT / "crates" / "helper" / "src").mkdir(parents=True)
            (PROJECT_ROOT / "crates" / "helper" / "src" / "lib.rs").write_text("")
            (src / "lib.rs").write_text("mod changed;\nmod vanished;\n")
            (src / "changed.rs").write_text("pub fn f() {}\n")
            (src / "vanished.rs").write_text("pub fn g() {}\n")
            base = snapshot()
            parents = ["-p", base]
            (src / "changed.rs").write_text(
                'pub fn f() {\n    panic!("invalid");\n}\n'
            )
            (src / "vanished.rs").unlink()
            return base, snapshot()

    def _checkout_violations(self, directory: str) -> list[tuple[str, int, str]]:
        with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)):
            base, head_commit = self._checkout_fixture(directory)
            return collect_violations(base, head_commit, enforce_head=True)

    def test_head_is_checked_under_two_checkouts(self) -> None:
        # The same diff must give the same answer wherever it is run: two
        # independent checkouts of the requested head agree on the added
        # panic. A checkout at a different revision is refused instead of
        # answering from the wrong source.
        with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
            violations = self._checkout_violations(first)
            self.assertEqual(violations, [("src/changed.rs", 2, '    panic!("invalid");')])
            self.assertEqual(self._checkout_violations(second), violations)

            with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(first)):
                base = run_git("rev-parse", "HEAD^").strip()
                with self.assertRaises(CheckoutMismatchError):
                    collect_violations(base, base, enforce_head=True)

    def test_head_rejects_a_checkout_with_uncommitted_changes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)):
                base, head = self._checkout_fixture(directory)
                (PROJECT_ROOT / "src" / "changed.rs").write_text("pub fn f() {}\n")
                with self.assertRaises(CheckoutMismatchError) as caught:
                    collect_violations(base, head, enforce_head=True)
            self.assertIn("uncommitted changes", str(caught.exception))

    def test_head_rejects_an_unknown_revision(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)):
                self._checkout_fixture(directory)
                with self.assertRaises(CheckoutMismatchError):
                    collect_violations("HEAD", "does-not-exist", enforce_head=True)

    def test_missing_file_is_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with mock.patch(f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)):
                base, head = self._checkout_fixture(directory)
                self.assertFalse((PROJECT_ROOT / "src" / "vanished.rs").exists())
                self.assertEqual(
                    collect_violations(base, head, enforce_head=True),
                    [("src/changed.rs", 2, '    panic!("invalid");')],
                )

    def test_module_ownership_with_real_git_diff_and_sibling_aliases(self) -> None:
        with tempfile.TemporaryDirectory() as directory, mock.patch(
            f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)
        ):
            run_git("init", "-q")

            def snapshot() -> str:
                run_git("add", "src", "crates")
                tree = run_git("write-tree").strip()
                return run_git(
                    "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                    "commit-tree", tree, "-m", "fixture", *parents,
                ).strip()

            parents: list[str] = []
            src = PROJECT_ROOT / "src"
            crate = PROJECT_ROOT / "crates/helper/src"
            (src / "bin").mkdir(parents=True)
            (crate / "nested/deep").mkdir(parents=True)
            (src / "lib.rs").write_text(
                "#[cfg(test)] mod foo;\n#[cfg(test)] mod bar;\nmod other;\nmod inner;\n"
            )
            (src / "other.rs").write_text('#[path = "foo.rs"] mod alias;\ninclude!("bar.rs");\n')
            (crate / "lib.rs").write_text("#[cfg(test)] mod nested;\n")
            (crate / "nested.rs").write_text("mod deep;\n")
            (crate / "nested/deep/mod.rs").write_text("mod leaf;\n")
            base = snapshot()
            parents = ["-p", base]
            bad = '    x.expect("missing")'
            body = f"pub fn f(x: Option<u8>) -> u8 {{\n{bad}\n}}\n"
            for name in ("foo.rs", "bar.rs", "bin/tool.rs"):
                (src / name).write_text(body)
            (src / "inner.rs").write_text("#![cfg(test)]\n" + body)
            (crate / "nested/deep/leaf.rs").write_text(body)
            self.assertEqual(
                collect_violations(base, snapshot()),
                [(f"src/{name}", 2, bad) for name in ("bar.rs", "bin/tool.rs", "foo.rs")],
            )

    def test_ungated_production_modules_are_still_checked(self) -> None:
        # The inherited gate must not leak: an ordinary production helper and a
        # same-named module outside the test-only subtree stay checkable.
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            self._write_gated_fixture(project_root)

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[
                        pathlib.Path("src/agent.rs"),
                        pathlib.Path("src/agent/group_chat_memory.rs"),
                    ],
                ),
                mock.patch(f"{__name__}.added_lines_for_file", return_value={2}),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(
            violations,
            [
                ("src/agent.rs", 2, '    value.expect("production helper");'),
                (
                    "src/agent/group_chat_memory.rs",
                    2,
                    '    value.expect("production module");',
                ),
            ],
        )

    # --- covered panic forms -------------------------------------------------

    def test_covered_panic_forms(self) -> None:
        source = "fn prod() {\n    %s\n}\n"
        for code in (
            'panic!("invalid");',
            'std::panic!("invalid");',
            "value.unwrap();",
            'value.expect("boom");',
            "assert!(ready);",
            "assert_eq!(left, right);",
            "assert_ne!(left, right);",
        ):
            with self.subTest(code=code):
                text = source % code
                self.assertEqual(
                    file_violations(pathlib.Path("src/example.rs"), {2}, text),
                    [("src/example.rs", 2, f"    {code}")],
                )

    def test_uncovered_forms_stay_quiet(self) -> None:
        source = "fn prod() {\n    %s\n}\n"
        for code in (
            "debug_assert!(ready);",
            "let handle = not_panic!(value);",
            "let total = left + right;",
            'let label = "panic!(x)";',
        ):
            with self.subTest(code=code):
                self.assertEqual(
                    file_violations(pathlib.Path("src/example.rs"), {2}, source % code),
                    [],
                )

    def test_collect_violations_reports_an_explicit_panic(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            project_root = pathlib.Path(directory)
            source = project_root / "src" / "fixture.rs"
            source.parent.mkdir()
            source.write_text(
                'fn prod() {\n    panic!("invalid");\n}\n', encoding="utf-8"
            )

            with (
                mock.patch(f"{__name__}.PROJECT_ROOT", project_root),
                mock.patch(
                    f"{__name__}.changed_rust_files",
                    return_value=[pathlib.Path("src/fixture.rs")],
                ),
                mock.patch(f"{__name__}.added_lines_for_file", return_value={2}),
            ):
                violations = collect_violations("base", "head")

        self.assertEqual(violations, [("src/fixture.rs", 2, '    panic!("invalid");')])

    # --- safety explanations -------------------------------------------------

    def test_safety_reason_accepted_placements(self) -> None:
        call = 'serde_json::to_string(&meta).expect("declarations serialize");'
        accepted = {
            "inline lowercase": f"fn f() {{\n    {call} // safety: only strings\n}}\n",
            "inline uppercase": f"fn f() {{\n    {call} // SAFETY: only strings\n}}\n",
            "line above": (
                "fn f() {\n    // SAFETY: only strings and lists of strings\n"
                f"    {call}\n}}\n"
            ),
            "block above": (
                "fn f() {\n    /* safety: only strings and lists of strings */\n"
                f"    {call}\n}}\n"
            ),
            "inside multiline expression": (
                "fn f() {\n    serde_json::to_string(&meta)\n"
                "        // safety: only strings and lists of strings\n"
                f"        .expect(\"declarations serialize\");\n}}\n"
            ),
            "multiline call, reason above": (
                "fn f() {\n    // safety: only strings and lists of strings\n"
                "    serde_json::to_string(&meta).expect(\n"
                '        "declarations serialize",\n    );\n}}\n'
            ),
        }
        for name, text in accepted.items():
            with self.subTest(placement=name):
                self.assertEqual(
                    file_violations(pathlib.Path("src/example.rs"), {1, 2, 3, 4, 5}, text),
                    [],
                )

    def test_safety_reason_rejected_forms(self) -> None:
        call = 'serde_json::to_string(&meta).expect("declarations serialize");'
        rejected = {
            "empty inline marker": f"fn f() {{\n    {call} // safety:\n}}\n",
            "empty marker with space": f"fn f() {{\n    {call} // safety: \n}}\n",
            "empty uppercase marker": f"fn f() {{\n    {call} // SAFETY:\n}}\n",
            "empty block marker": f"fn f() {{\n    {call} /* safety: */\n}}\n",
            "no comment": f"fn f() {{\n    {call}\n}}\n",
            "unrelated comment above": (
                "fn f() {\n    // the record is stored verbatim\n" f"    {call}\n}}\n"
            ),
            "comment belonging to the previous statement": (
                "fn f() {\n    let name = meta.name.clone(); // safety: set at build time\n"
                f"    {call}\n}}\n"
            ),
            "comment separated by a blank line": (
                "fn f() {\n    // safety: only strings and lists of strings\n\n"
                f"    {call}\n}}\n"
            ),
            "marker inside a string literal": (
                "fn f() {\n"
                f'    {call} // message was "// safety: inline"\n'
                "}\n"
            ),
            "marker in a trailing comment of another statement": (
                "fn f() {\n    let label = \"x\"; // safety: literal\n"
                f"    {call}\n}}\n"
            ),
        }
        for name, text in rejected.items():
            with self.subTest(form=name):
                violations = file_violations(
                    pathlib.Path("src/example.rs"), {1, 2, 3, 4, 5}, text
                )
                self.assertEqual(len(violations), 1, text)
                self.assertIn('.expect("declarations serialize");', violations[0][2])

    def test_safety_reason_does_not_leak_to_other_calls(self) -> None:
        text = (
            "fn f() {\n"
            '    first().expect("a"); // safety: first is infallible\n'
            '    second().expect("b");\n'
            "}\n"
        )
        self.assertEqual(
            file_violations(pathlib.Path("src/example.rs"), {2, 3}, text),
            [("src/example.rs", 3, '    second().expect("b");')],
        )

    def test_safety_marker_spellings(self) -> None:
        for comment, accepted in (
            ("// safety: only strings", True),
            ("// SAFETY: only strings", True),
            ("/// SAFETY: only strings", True),
            ("/* safety: only strings */", True),
            ("/** safety: only strings */", True),
            (" * safety: continued reason", True),
            ("   // safety: indented reason", True),
            ("// safety:", False),
            ("// safety:   ", False),
            ("/// SAFETY:", False),
            ("/* safety: */", False),
            ('// message was "// safety: inline"', False),
            ("// the record is stored verbatim", False),
            ("// safe: not a marker", False),
            ("// x = a * safety: nope", False),
        ):
            with self.subTest(comment=comment):
                self.assertEqual(has_safety_reason(comment), accepted)

    def test_safety_marker_inside_a_string_literal_is_not_a_comment(self) -> None:
        text = (
            "fn f() {\n"
            '    let note = "the panic is deliberate";\n'
            '    value.expect("boom");\n'
            "}\n"
        )
        self.assertEqual(
            file_violations(pathlib.Path("src/example.rs"), {3}, text),
            [("src/example.rs", 3, '    value.expect("boom");')],
        )


if __name__ == "__main__":
    sys.exit(main())
