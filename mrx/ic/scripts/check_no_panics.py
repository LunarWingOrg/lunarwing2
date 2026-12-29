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
An inline `cfg` must require `test` (directly or as a term of `all`).
The exemption ends with the attributed item, field or statement.

A covered call is exempt only when a `safety:` comment documents it: the
marker must open a comment (line, doc or block, any capitalisation) that is
on the call line, elsewhere in the expression (including its closing line),
or in the comment block directly above it. Each nonempty reason documents
one call. A bare marker, a marker quoted inside a comment or a string
literal, and explanations for other statements or match arms do not count.

The checker reads sources from the working tree. An explicit `--head`
(including `HEAD`) requires the requested checkout and clean Rust inputs
in the affected module trees, including declarations and possible aliases.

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
DELIMITERS = re.compile(r"[;{},()\[\]]")
# In expressions Rust uses `::<...>`. Also recognize a type path immediately
# after a binding's type annotation. A comparison such as `a < b` is neither.
TYPE_ARGUMENT_START = re.compile(
    r"::\s*<"
    r"|\b(?:let|static|const)\s+(?:mut\s+)?(?:r#)?\w+\s*:\s*[\w:]+\s*<"
)
TYPE_DELIMITERS = re.compile(r"->|=>|[<>;{}()\[\]]")
PROJECT_ROOT = pathlib.Path(__file__).resolve().parents[1]
OUTER_ATTRIBUTE = re.compile(r"#\s*\[(?:[^\[\]]|\[[^\[\]]*\])*\]\s*")
TEST_CANDIDATE = re.compile(rf"(?:{OUTER_ATTRIBUTE.pattern})+|\bmod\s+tests\b(?=\s*{{)")
TEST_ATTR_PATTERN = re.compile(
    r"#\s*\[\s*(?:"
    r"test"
    r"|tokio::test(?:\s*\([^]]*\))?"
    r"|rstest(?:\s*\([^]]*\))?"
    r"|test_case(?:\s*\([^]]*\))?"
    r"|cfg\s*\(\s*(?:test|all\s*\((?P<terms>[^]]*)\))\s*,?\s*\)"
    r")\s*\]\s*"
)
VISIBILITY = r"(?:(?:pub(?:\([^)]*\))?|crate)\s+)?"
ITEM_PATTERN = re.compile(
    VISIBILITY + r"(?:(?:async|unsafe|const)\s+)*"
    r"(?:fn|mod|struct|enum|trait|union|impl)\b"
)
SEMICOLON_DECLARATION = re.compile(
    VISIBILITY + r"(?:(?:let|static|type|use)\b|const\s+(?:r#)?\w+\s*:)"
)
BLOCK_CONTINUATION = re.compile(r"\s*(?:else\b|\.(?!\.)|\?)")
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


def lex_line(line: str, state: LexerState) -> tuple[str, list[tuple[int, str]]]:
    """Return the `(code, comments)` views of one line, advancing `state`.

    `code` blanks comment, string and char-literal contents so brace
    counting and pattern matching never see literals. `comments` holds the
    starting column and text of each comment segment, including any block
    comment continued from an earlier line.
    """
    chars = list(line)
    out = [" "] * len(chars)
    comments: list[tuple[int, str]] = []
    comment_start = 0
    i = 0

    while i < len(chars):
        ch = chars[i]
        nxt = chars[i + 1] if i + 1 < len(chars) else ""

        if state.block_comment_depth:
            if ch == "/" and nxt == "*":
                state.block_comment_depth += 1
                i += 2
                continue
            if ch == "*" and nxt == "/":
                state.block_comment_depth -= 1
                i += 2
                if not state.block_comment_depth:
                    comments.append((comment_start, line[comment_start:i]))
                continue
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
            comments.append((i, line[i:]))
            break
        if ch == "/" and nxt == "*":
            state.block_comment_depth += 1
            comment_start = i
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

    if state.block_comment_depth:
        comments.append((comment_start, line[comment_start:]))
    return "".join(out), comments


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


Position = tuple[int, int]  # one-based line, zero-based column
Token = tuple[int, int, str]


def type_argument_close(code: str, start: int) -> int | None:
    """Find the matching `>` after a known type-argument opener."""
    angles = 1
    depth = 0
    for token in TYPE_DELIMITERS.finditer(code, start):
        char = token[0]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            if not depth:
                break
            depth -= 1
        elif depth or char == "->":
            continue  # grouped types, const expressions and function return arrows
        elif char in (";", "=>"):
            break
        elif char == "<":
            angles += 1
        elif char == ">":
            angles -= 1
            if not angles:
                return token.start()
    return None


def group_type_arguments(codes: list[str]) -> list[str]:
    """Give balanced type arguments the same boundaries as a parenthesized group.

    Keep line and column offsets intact for the scope and safety scans. An
    ambiguous or unfinished group must not hide a real argument or arm comma.
    """
    code = "\n".join(codes)
    pieces = []
    cursor = 0
    for opener in TYPE_ARGUMENT_START.finditer(code):
        if opener.start() < cursor:
            continue
        close = type_argument_close(code, opener.end())
        if close is not None:
            pieces.extend((code[cursor:opener.end() - 1], "(", code[opener.end():close], ")"))
            cursor = close + 1
    if not pieces:
        return codes
    pieces.append(code[cursor:])
    return "".join(pieces).split("\n")


def nearby_call(tokens: list[Token], index: int, step: int) -> Position | None:
    """Find the nearest covered call in this expression, in either direction.

    Commas separate arms and arguments, except inside a nested group crossed
    on the way to the call (e.g. a tuple in its receiver or its own arguments).
    Skip brace groups nested inside parentheses or brackets: a struct pattern
    may be part of an assertion, but a call inside a match needs its own reason.
    """
    opening, closing = ("([", ")]") if step > 0 else (")]", "([")
    enter_block = "{" if step > 0 else "}"
    depth = blocks = 0
    for index in range(index, len(tokens) if step > 0 else -1, step):
        line, column, kind = tokens[index]
        if depth and kind in ("{", "}"):
            blocks += 1 if kind == enter_block else -1
            continue
        if blocks:
            continue
        if kind == "call":
            return line, column
        if kind == "{" and step < 0 and index and tokens[index - 1][2] == "call":
            return tokens[index - 1][:2]  # brace-delimited macro, e.g. assert! { ... }
        if kind in (";", "{", "}") or (kind in (",", "blank") and not depth):
            break
        if kind in opening:
            depth += 1
        elif kind in closing and depth:
            depth -= 1
    return None


def reason_target(tokens: list[Token], index: int, codes: list[str]) -> Position | None:
    """Attach a trailing comment to the left and a leading one to the right."""
    line, column, _ = tokens[index]
    code = codes[line - 1]
    before = code[:column].rstrip()
    if not before:
        return nearby_call(tokens, index + 1, 1)
    if before.endswith((";", ",", "{", "}")) and tokens[index - 1][2] != "repeat":
        after = code[column:].lstrip()
        if after and after[0] not in "})],;":
            # A block comment introducing another expression on the same line.
            return nearby_call(tokens, index + 1, 1)
        if before.endswith("{"):
            return nearby_call(tokens, index - 2, -1)  # condition, never its body
        # Step over the trailing separator, including `; }` or `},` on a
        # single line. Never carry the reason forward to the next statement.
        end = index - 1
        if before.endswith((";", ",")):
            end -= 1
            before = before[:-1].rstrip()
        if before.endswith("}"):
            end -= 1
            if before[:-1].rstrip().endswith(";"):
                end -= 1
        return nearby_call(tokens, end, -1)
    return nearby_call(tokens, index - 1, -1) or nearby_call(tokens, index + 1, 1)


def documented_calls(
    lines: list[str], codes: list[str], calls: set[Position], reasons: list[Position]
) -> set[Position]:
    """Bind each reason once, including calls on unchanged lines in the search."""
    if not reasons:
        return set()
    tokens = [(line, col, "call") for line, col in calls]
    tokens.extend((line, col, "reason") for line, col in reasons)
    for line, code in enumerate(codes, 1):
        if not lines[line - 1].strip():
            tokens.append((line, 0, "blank"))
        tokens.extend((line, m.start(), m[0]) for m in DELIMITERS.finditer(code))
    tokens.sort()

    # Resolve nesting before searching in either direction. The semicolon
    # in [value; length] belongs to the array, even for a reason inside it.
    groups: list[tuple[str, Position | None]] = []
    markers: list[tuple[int, Position | None]] = []
    for i, (line, column, kind) in enumerate(tokens):
        if kind in ("(", "[", "{"):
            owner = tokens[i - 1][:2] if i and tokens[i - 1][2] == "call" else None
            groups.append((kind, owner))
        elif kind in (")", "]", "}") and groups:
            groups.pop()
        elif kind == ";" and groups and groups[-1][0] == "[":
            tokens[i] = (line, column, "repeat")
        elif kind == "reason":
            markers.append((i, groups[-1][1] if groups else None))

    documented = set()
    for i, owner in markers:
        # A standalone reason between arguments may document the enclosing call.
        call = reason_target(tokens, i, codes) or owner
        if call is not None:
            documented.add(call)
    return documented


def is_test_attribute(attribute: str) -> bool:
    """Only a direct `test` term makes a cfg(all(...)) test-only."""
    match = TEST_ATTR_PATTERN.fullmatch(attribute)
    if not match:
        return False
    terms = match["terms"]
    if terms is None:
        return True  # test attributes and cfg(test)
    start = depth = 0
    for index, char in enumerate(terms + ","):
        if char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
        elif char == "," and not depth:
            if terms[start:index].strip() == "test":
                return True
            start = index + 1
    return False


def test_item_end(code: str, start: int) -> int:
    """Balance the attributed body from its first token, even on one line."""
    # Bindings and static initializers can contain commas and multiple
    # top-level blocks. Only their own semicolon terminates the declaration.
    declaration = SEMICOLON_DECLARATION.match(code, start)
    item = ITEM_PATTERN.match(code, start)
    depth = 0
    for token in DELIMITERS.finditer(code, start):
        char = token[0]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            if not depth:
                return token.start()
            depth -= 1
        if depth:
            continue
        if char == ";":
            return token.end()
        if declaration:
            continue
        if char == "," and not item:  # field, not a generic parameter or where clause
            return token.end()
        if char == "}" and not BLOCK_CONTINUATION.match(code, token.end()):
            return token.end()
    return start  # no proven end: keep checking


def test_item_spans(code: str) -> list[tuple[int, int]]:
    """Find disjoint test-only spans in already sanitized Rust source."""
    spans = []
    cursor = 0
    while marker := TEST_CANDIDATE.search(code, cursor):
        cursor = marker.end()
        if marker[0].startswith("#"):
            attributes = OUTER_ATTRIBUTE.finditer(marker[0])
            if not any(is_test_attribute(attr[0]) for attr in attributes):
                continue
            start = cursor
        else:
            start = marker.start()  # bare mod tests
        end = test_item_end(code, start)
        if end > start:
            spans.append((start, end))
            cursor = end
    return spans


def production_call_lines(codes: list[str], calls: set[Position]) -> set[int]:
    """Compare call columns with test spans before collapsing to line numbers."""
    offsets = [0]
    for code in codes:
        offsets.append(offsets[-1] + len(code) + 1)
    spans = iter(test_item_spans("\n".join(codes)))
    span = next(spans, None)
    production = set()
    for line, column in sorted(calls):
        position = offsets[line - 1] + column
        while span and position >= span[1]:
            span = next(spans, None)
        if not span or position < span[0]:
            production.add(line)
    return production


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


def lex_file(text: str) -> tuple[list[str], list[str], list[Position]]:
    """Return raw lines, sanitized code and positions of genuine safety reasons."""
    raw_lines = text.splitlines()
    lexer = LexerState()
    codes = []
    reasons = []
    for number, line in enumerate(raw_lines, 1):
        code, comments = lex_line(line, lexer)
        codes.append(code)
        reasons.extend((number, col) for col, segment in comments if has_safety_reason(segment))
    return raw_lines, codes, reasons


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


def module_root(path: pathlib.Path) -> pathlib.Path | None:
    """The source tree consulted for parent declarations and sibling aliases."""
    return next((p for p in path.parents if p.name == "src"), None)


def is_cfg_test_module_path(
    path: pathlib.Path,
    cache: ModuleIndex | None = None,
) -> bool:
    """Follow ordinary module files from both crate roots, requiring a
    positive test gate and an unambiguous path all the way to the child."""
    path = PROJECT_ROOT / path
    if not path.is_relative_to(PROJECT_ROOT):
        return False
    src = module_root(path)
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
        "-z",
        "--relative",
        f"{base}...{head}",
        "--",
        "src",
        "crates",
    )
    files = []
    for line in output.split("\0"):
        if line.endswith(".rs") and (line.startswith("src/") or line.startswith("crates/")):
            files.append(pathlib.Path(line))
    return files


def working_tree_paths(commit: str) -> set[pathlib.Path]:
    """Include both ends of renames and untracked files, even ignored ones.

    Module lookup uses is_file() and rglob(), neither of which observes Git
    ignore rules. A new sibling can introduce a #[path] or include! alias.
    """
    paths = ("--", "src", "crates")
    tracked = run_git("diff", "--name-only", "--relative", "--no-renames", "-z", commit, *paths)
    untracked = run_git("ls-files", "--others", "-z", *paths)
    return {pathlib.Path(p) for p in (tracked + untracked).split("\0") if p.endswith(".rs")}


def verify_head_revision(head: str) -> str:
    """Pin an explicit head once for the checkout check and all diffs."""
    try:
        head_commit = run_git("rev-parse", "--verify", f"{head}^{{commit}}").strip()
    except subprocess.CalledProcessError as error:
        raise CheckoutMismatchError(
            f"cannot resolve --head {head!r} to a commit in this repository"
        ) from error
    current = run_git("rev-parse", "HEAD").strip()
    if head_commit != current:
        raise CheckoutMismatchError(
            f"--head {head!r} is {head_commit} but the checkout is at {current}; "
            f"check out {head_commit} (or pass --head HEAD) so the sources match the diff"
        )
    return head_commit


def verify_checkout_matches_head(head: str, changed: list[pathlib.Path]) -> None:
    """Check the changed sources and all Rust files used to classify them."""
    inputs = {path for path in changed if not is_test_only_path(path)}
    if not inputs:
        return
    roots = {root for path in inputs if (root := module_root(path)) is not None}
    dirty = sorted(
        str(path) for path in working_tree_paths(head)
        if path in inputs or not roots.isdisjoint(path.parents)
    )
    if dirty:
        raise CheckoutMismatchError(
            f"uncommitted changes in Rust sources or module context for --head {head} "
            f"({', '.join(dirty)}); use a clean checkout so the sources match the diff"
        )


def file_violations(
    path: pathlib.Path, added_lines: set[int], text: str
) -> list[tuple[str, int, str]]:
    """Covered panic forms on `added_lines` of one production source."""
    lines, sanitized, reasons = lex_file(text)
    calls = {
        (line_no, match.start())
        for line_no, code in enumerate(sanitized, 1)
        for match in PANIC_PATTERN.finditer(code)
    }
    if not calls:
        return []
    structure = group_type_arguments(sanitized)
    documented = documented_calls(lines, structure, calls, reasons)
    uncovered = production_call_lines(structure, calls - documented)
    return [
        (str(path), line_no, lines[line_no - 1].rstrip())
        for line_no in sorted(added_lines & uncovered)
    ]


def collect_violations(
    base: str, head: str, enforce_head: bool = False
) -> list[tuple[str, int, str]]:
    violations: list[tuple[str, int, str]] = []
    module_cache = ModuleIndex()

    if enforce_head:
        head = verify_head_revision(head)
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
    print("reason per call: '// safety: <reason>' directly above the expression or")
    print("within it, including its closing line. Keep statements and match arms separate.")
    print("")
    for path, line_no, line in violations[:20]:
        print(f"{path}:{line_no}: {line}")
    print("")
    print(f"Total: {len(violations)} violation(s)")
    return 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base")
    parser.add_argument("--head", help="require this checkout and clean Rust module inputs")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(CheckNoPanicsTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if not args.base:
        parser.error("--base is required unless --self-test is used")

    try:
        explicit = args.head is not None
        violations = collect_violations(
            args.base, args.head if explicit else "HEAD", enforce_head=explicit
        )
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
        output = "src/agent.rs\0crates/example/src/lib.rs\0ic/src/wrong.rs\0README.md\0"
        with mock.patch(f"{__name__}.run_git", return_value=output) as run:
            files = changed_rust_files("base", "head")

        self.assertEqual(
            files,
            [pathlib.Path("src/agent.rs"), pathlib.Path("crates/example/src/lib.rs")],
        )
        run.assert_called_once_with(
            "diff",
            "--name-only",
            "-z",
            "--relative",
            "base...head",
            "--",
            "src",
            "crates",
        )

    def _test_lines(self, lines: list[str]) -> set[int]:
        """Probe the first token of each fixture line using the call classifier."""
        _, codes, _ = lex_file("".join(lines))
        probes = {(i, len(code) - len(code.lstrip())) for i, code in enumerate(codes, 1)}
        return {i for i, _ in probes} - production_call_lines(group_type_arguments(codes), probes)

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

        self.assertEqual(self._test_lines(lines), {2, 3, 4})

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

        self.assertEqual(self._test_lines(lines), {2, 3, 4, 5})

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

                self.assertEqual(self._test_lines(lines), {2, 3, 4})

    def test_named_tests_module_marks_context(self) -> None:
        lines = [
            "mod tests {\n",
            "    fn helper() {\n",
            "        assert!(true);\n",
            "    }\n",
            "}\n",
        ]

        self.assertEqual(self._test_lines(lines), {1, 2, 3, 4, 5})

    def test_test_body_ends_at_its_closing_brace(self) -> None:
        prod = 'fn production() { panic!("fixture"); }'
        for test in (
            "#[test]\nfn smoke() {}",
            "#[test]\nfn smoke() { assert!(true); }",
            "#[test] fn smoke() { assert!(true); }",
            "#[tokio::test]\nasync fn smoke() { if true { assert!(true); } }",
            "#[cfg(test)]\n#[allow(dead_code)]\nfn helper() { panic!(); }",
            "mod tests {}",
            "mod tests { fn helper() { panic!(); } }",
            "#[cfg(test)]\nmod helper;",
            "#[cfg(test)]\nuse crate::{a, b};",
        ):
            for separator in ("\n", " "):
                with self.subTest(test=test, separator=separator):
                    text = test + separator + prod
                    lines = text.splitlines()
                    added = set(range(1, len(lines) + 1))
                    self.assertEqual(
                        file_violations(pathlib.Path("src/f.rs"), added, text),
                        [("src/f.rs", len(lines), lines[-1])],
                    )

    def test_test_attribute_stays_on_its_field(self) -> None:
        for field in (
            "#[cfg(test)]\n    hook: bool,",
            "#[cfg(test)] pub(crate) hook: bool",
            "#[cfg(test)]\n    #[allow(dead_code)]\n    hook: bool,\n    value: u8,",
        ):
            with self.subTest(field=field):
                text = f"struct State {{\n    {field}\n}}\nfn production() {{\n    panic!();\n}}"
                count = len(text.splitlines())
                self.assertEqual(
                    file_violations(pathlib.Path("src/f.rs"), set(range(1, count + 1)), text),
                    [("src/f.rs", count - 1, "    panic!();")],
                )

        text = (
            "fn create() -> State {\n"
            "    State {\n"
            "        #[cfg(test)]\n"
            "        hook: Some(true).unwrap(),\n"
            "        value: value.unwrap(),\n"
            "    }\n"
            "}\n"
        )
        self.assertEqual(
            file_violations(pathlib.Path("src/f.rs"), {4, 5}, text),
            [("src/f.rs", 5, "        value: value.unwrap(),")],
        )

    def test_cfg_must_require_test_for_an_inline_exemption(self) -> None:
        for condition, test_only in (
            ("test", True),
            ("all(test, unix)", True),
            ("all(unix, test)", True),
            ('all(test, not(target_env = "msvc"))', True),
            ("not(test)", False),
            ("any(test, unix)", False),
            ("all(not(test), unix)", False),
            ("all(unix, any(test, windows))", False),
            ('feature = "test"', False),
        ):
            with self.subTest(condition=condition):
                text = f"#[cfg({condition})]\nfn f() {{\n    panic!();\n}}\n"
                self.assertEqual(
                    file_violations(pathlib.Path("src/f.rs"), {3}, text),
                    [] if test_only else [("src/f.rs", 3, "    panic!();")],
                )

    def test_cfg_applies_to_one_complete_statement(self) -> None:
        text = (
            "fn f() {\n"
            "    #[cfg(test)]\n"
            "    if enabled { a.unwrap(); } else { b.unwrap(); }\n"
            "    #[cfg(test)] let _ = c.unwrap();\n"
            "    d.unwrap();\n"
            "}\n"
        )
        self.assertEqual(
            file_violations(pathlib.Path("src/f.rs"), {3, 4, 5}, text),
            [("src/f.rs", 5, "    d.unwrap();")],
        )

    def test_cfg_static_includes_generic_type_and_initializer(self) -> None:
        path = pathlib.Path("src/fixture.rs")
        fixture = (
            "use std::{collections::HashMap, sync::LazyLock};\n"
            "#[cfg(test)]\n"
            "static FIXTURE: LazyLock<HashMap<u8, u8>> = LazyLock::new(|| {\n"
            "    let value = Some(7).unwrap();\n"
            "    HashMap::from([(1, value)])\n"
            "});\n"
            'fn production() { panic!("prod"); }\n'
        )
        for visibility in ("", "pub(crate) "):
            with self.subTest(visibility=visibility):
                text = fixture.replace("static FIXTURE", visibility + "static FIXTURE")
                self.assertEqual(
                    file_violations(path, {4, 7}, text),
                    [(str(path), 7, 'fn production() { panic!("prod"); }')],
                )
                self.assertEqual(
                    file_violations(path, {4}, text.replace("#[cfg(test)]", "")),
                    [(str(path), 4, "    let value = Some(7).unwrap();")],
                )

    def test_cfg_includes_expression_continuations_until_the_statement_ends(self) -> None:
        path = pathlib.Path("src/fixture.rs")
        for statement in (
            "let _ = if true { Some(1) } else { None }.unwrap();",
            "let _ = match flag { true => Some(1), false => None }.unwrap();",
            "let _ = { let n = 1; Some(n) }\n    .unwrap();",
            "let _n: Result<u8, u8> = Some(Ok(1)).unwrap();",
            "if true { Some(1) } else { None }.unwrap();",
        ):
            with self.subTest(statement=statement):
                text = f"fn f(flag: bool) {{\n    #[cfg(test)] {statement}\n    other.unwrap();\n}}"
                last = len(text.splitlines()) - 1
                self.assertEqual(
                    file_violations(path, {last - 1, last}, text),
                    [(str(path), last, "    other.unwrap();")],
                )
                self.assertEqual(
                    len(file_violations(path, {last - 1}, text.replace("#[cfg(test)]", ""))), 1
                )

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

        self.assertEqual(self._test_lines(lines), {5, 6, 7, 8, 9, 10})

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

        self.assertEqual(self._test_lines(lines), {4, 5, 6})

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

        self.assertEqual(self._test_lines(lines), {5, 6, 7, 8, 9, 10})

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

        self.assertEqual(self._test_lines(lines), {5, 6})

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

        self.assertEqual(self._test_lines(lines), {2, 3, 4})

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

        self.assertEqual(self._test_lines(lines), {2, 3, 4, 5, 6, 7})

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

        self.assertEqual(self._test_lines(lines), {1, 2, 3, 4, 5})

    def test_collect_violations_balances_test_body_after_stray_quote(self) -> None:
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

    def test_explicit_head_rejects_dirty_module_inputs(self) -> None:
        # Exercise argument parsing as well as the checkout guard: HEAD is
        # also the spelling used by the wrapper when CI_COMMIT_SHA is unset.
        with tempfile.TemporaryDirectory() as directory, mock.patch(
            f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)
        ):
            base, head = self._checkout_fixture(directory)
            parent = PROJECT_ROOT / "src/lib.rs"
            child = PROJECT_ROOT / "src/changed.rs"
            for path, replacement in (
                (parent, "#[cfg(test)]\nmod changed;\nmod vanished;\n"),
                (parent, None),
                (child, "pub fn f() {}\n"),
                (child, None),
            ):
                original = path.read_text()
                if replacement is None:
                    path.unlink()
                else:
                    path.write_text(replacement)
                for revision in (head, "HEAD"):
                    args = ["check_no_panics.py", "--base", base, "--head", revision]
                    with (
                        self.subTest(path=path.name, missing=replacement is None, head=revision),
                        mock.patch.object(sys, "argv", args),
                        mock.patch("builtins.print") as output,
                    ):
                        self.assertEqual(main(), 2)
                        self.assertIn(path.name, output.call_args.args[0])
                path.write_text(original)

    def test_head_checks_sibling_aliases_only_in_the_relevant_source_tree(self) -> None:
        with tempfile.TemporaryDirectory() as directory, mock.patch(
            f"{__name__}.PROJECT_ROOT", pathlib.Path(directory)
        ):
            base, head = self._checkout_fixture(directory)
            (PROJECT_ROOT / "crates/helper/src/lib.rs").write_text("mod unrelated;\n")
            self.assertEqual(len(collect_violations(base, head, enforce_head=True)), 1)
            alias = PROJECT_ROOT / "src/alias.rs"
            alias.write_text('#[path = "changed.rs"] mod production;\n')
            with self.assertRaisesRegex(CheckoutMismatchError, "alias.rs"):
                collect_violations(base, head, enforce_head=True)
            (PROJECT_ROOT / ".gitignore").write_text("src/alias.rs\n")
            with self.assertRaisesRegex(CheckoutMismatchError, "alias.rs"):
                collect_violations(base, head, enforce_head=True)
            run_git("add", "-f", "src/alias.rs")
            with self.assertRaisesRegex(CheckoutMismatchError, "alias.rs"):
                collect_violations(base, head, enforce_head=True)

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
            "inside arguments": (
                "fn f() {\n    Some(1).expect(\n"
                '        // safety: Some is present\n        "present",\n    );\n}\n'
            ),
            "after last argument": (
                "fn f() {\n    Some(1).expect(\n"
                '        "present",\n        // safety: Some is present\n    );\n}\n'
            ),
            "condition": "if Some(true).unwrap() { // safety: Some is present\n}\n",
            "nested pattern": "assert!(matches!(x, Item { .. })); // safety: fixed variant\n",
            "brace macro": "assert! { true } // safety: constant\n",
            "block comment before closing brace": "fn f() { assert!(true); /* safety: true */ }\n",
            "single-line body": "fn f() { Some(1).unwrap(); } // safety: Some is present\n",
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
            "marker quoted in a comment": (
                "fn f() {\n"
                f'    {call} // message was "// safety: inline"\n'
                "}\n"
            ),
            "marker in a trailing comment of another statement": (
                "fn f() {\n    let label = \"x\"; // safety: literal\n"
                f"    {call}\n}}\n"
            ),
            "reason outside a nested match": (
                "let _ = Some(match v {\n"
                f"    true => {call[:-1]},\n    false => String::new(),\n"
                "}); // safety: outer expression\n"
            ),
            "condition comment does not cover body": (
                f"if enabled {{ // safety: always enabled\n    {call}\n}}\n"
            ),
        }
        for name, text in rejected.items():
            with self.subTest(form=name):
                violations = file_violations(
                    pathlib.Path("src/example.rs"), {1, 2, 3, 4, 5}, text
                )
                self.assertEqual(len(violations), 1, text)
                self.assertIn(call[:-1], violations[0][2])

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

    def test_safety_reason_stays_with_its_match_arm(self) -> None:
        text = (
            "fn f(v: bool) {\n"
            "    match v {\n"
            "        true => Some(1).unwrap(), // safety: Some is present\n"
            '        false => panic!("unhandled"),\n'
            "    };\n"
            "}\n"
        )
        for added in ({3, 4}, {4}):
            with self.subTest(added=added):
                self.assertEqual(
                    file_violations(pathlib.Path("src/example.rs"), added, text),
                    [("src/example.rs", 4, '        false => panic!("unhandled"),')],
                )

    def test_trailing_reason_on_block_arm_never_documents_next_arm(self) -> None:
        for separator in ("", ","):
            text = (
                "match v {\n"
                f"    true => {{ Some(1).unwrap() }}{separator} // safety: Some is present\n"
                '    false => panic!("unhandled"),\n'
                "}\n"
            )
            self.assertEqual(
                file_violations(pathlib.Path("src/f.rs"), {2, 3}, text),
                [("src/f.rs", 3, '    false => panic!("unhandled"),')],
            )

    def test_safety_reasons_are_per_call_even_on_one_line(self) -> None:
        for code, allowed in (
            ("Some(1).unwrap(); panic!(); // safety: first", False),
            ("/* safety: first */ Some(1).unwrap(); panic!();", False),
            ("Some(1).unwrap(); let _n = 2; // safety: second", False),
            ("Some(1).unwrap(); /* safety: first */ panic!();", False),
            ("/* safety: first */ Some(1).unwrap(); Some(2).unwrap(); // safety: second", True),
            ("let _ = (a.unwrap(), b.unwrap()); // safety: second", False),
            ("let _ = (a.unwrap() /* safety: first */, b.unwrap() /* safety: second */);", True),
        ):
            with self.subTest(code=code):
                text = f"fn f() {{\n    {code}\n}}\n"
                self.assertEqual(not file_violations(pathlib.Path("src/f.rs"), {2}, text), allowed)

    def test_multiline_reason_on_closing_line_covers_only_its_call(self) -> None:
        text = (
            "fn f() {\n"
            "    let _n = Some(1).expect(\n"
            '        "present, not a ); delimiter",\n'
            "    ); // safety: Some is present\n"
            "    other.unwrap();\n"
            "}\n"
        )
        path = pathlib.Path("src/f.rs")
        self.assertEqual(file_violations(path, {2}, text), [])
        self.assertEqual(
            file_violations(path, {2, 5}, text), [(str(path), 5, "    other.unwrap();")]
        )

    def test_nested_commas_do_not_split_the_receiver_from_its_reason(self) -> None:
        text = (
            "fn f() {\n"
            "    // SAFETY: only strings and lists of strings\n"
            "    let declarations = serde_json::to_string(&(\n"
            "        &meta.name, &meta.description, &meta.activation,\n"
            "    ))\n"
            '    .expect("serializable");\n'
            "}\n"
        )
        self.assertEqual(file_violations(pathlib.Path("src/f.rs"), {6}, text), [])

    def test_array_repeat_is_not_a_statement_boundary(self) -> None:
        path = pathlib.Path("src/f.rs")
        for array in ("[1; 4]", "[1, 1, 1, 1]", "[[1; 2]; 4]"):
            with self.subTest(array=array):
                text = (
                    "fn f() {\n"
                    "    // safety: the literal contains four entries\n"
                    f"    let _n = {array}.first().unwrap();\n"
                    "    other.unwrap();\n"
                    "}\n"
                )
                self.assertEqual(
                    file_violations(path, {3, 4}, text),
                    [(str(path), 4, "    other.unwrap();")],
                )

        text = "assert_eq!(a, [1; 4]); // safety: fixed array\n"
        self.assertEqual(file_violations(path, {1}, text), [])
        text = "let _n = [\n    // safety: four entries\n    1; 4\n].first().unwrap();\n"
        self.assertEqual(file_violations(path, {4}, text), [])
        text = "let _n = [1; // safety: four entries\n    4].first().unwrap();\n"
        self.assertEqual(file_violations(path, {2}, text), [])
        text = "// safety: four entries\nlet a = [1; 4];\nother.unwrap();\n"
        self.assertEqual(file_violations(path, {3}, text), [(str(path), 3, "other.unwrap();")])

    def test_leading_reason_crosses_nested_type_arguments(self) -> None:
        path = pathlib.Path("src/f.rs")
        for result in (
            "Result<Vec<_>, _>",
            "Result<\n            Vec<_>,\n            _,\n        >",
        ):
            with self.subTest(result=result):
                text = (
                    "fn parse() -> Vec<u8> {\n"
                    "    // safety: all entries are single decimal digits\n"
                    '    ["1", "2"]\n'
                    "        .into_iter()\n"
                    "        .map(str::parse::<u8>)\n"
                    f"        .collect::<{result}>()\n"
                    "        .unwrap()\n"
                    "}\n"
                )
                line = len(text.splitlines()) - 1
                self.assertEqual(file_violations(path, {line}, text), [])
                self.assertEqual(
                    file_violations(path, {line}, text.replace("safety:", "note:")),
                    [(str(path), line, "        .unwrap()")],
                )

    def test_type_groups_preserve_offsets_and_internal_delimiters(self) -> None:
        path = pathlib.Path("src/f.rs")
        for expression in (
            "let n: Result<u8, u8> = Some(Ok(1)).unwrap();",
            "convert::<fn(u8) -> Result<u8, E>, _>(n).unwrap();",
            "convert::<{ 1 << 2 }, Result<u8, E>>(n).unwrap();",
        ):
            with self.subTest(expression=expression):
                text = f"// safety: conversion is infallible\n{expression}\nother.unwrap();"
                self.assertEqual(
                    file_violations(path, {2, 3}, text), [(str(path), 3, "other.unwrap();")]
                )
                grouped = group_type_arguments([expression])[0]
                self.assertEqual(grouped.index(".unwrap"), expression.index(".unwrap"))

    def test_type_arguments_do_not_join_neighboring_expressions(self) -> None:
        path = pathlib.Path("src/f.rs")
        for first, second in (
            ("convert::<u8, u16>(n),", "other.unwrap(),"),
            ("a < b,", "other.unwrap() > c,"),
            ("true => convert::<u8, u16>(n).unwrap(),", 'false => panic!("prod"),'),
        ):
            with self.subTest(first=first):
                text = f"// safety: first expression only\n{first}\n{second}\n"
                self.assertEqual(file_violations(path, {2, 3}, text), [(str(path), 3, second)])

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
            '    value.expect("// safety: a string is not a comment");\n'
            "}\n"
        )
        self.assertEqual(
            file_violations(pathlib.Path("src/example.rs"), {2}, text),
            [("src/example.rs", 2, '    value.expect("// safety: a string is not a comment");')],
        )


if __name__ == "__main__":
    sys.exit(main())
