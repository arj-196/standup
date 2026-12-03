"""Write `seqmatch_cases.json`: CPython's own `difflib.SequenceMatcher`
answers for the Rust hand port in `rust/src/watchstream.rs`
(docs/rust-port-plan.md § 8 D4).

Each case is an (old, new) pair of texts, as the Watch's git watcher diffs
two snapshots of a dirty file. Recorded per case: both `str.splitlines()`
lengths, `find_longest_match` over the whole range, `get_matching_blocks()`,
`get_opcodes()`, and the (added, removed) blocks `_GitWatcher._line_diff`
returns. Random pairs over small alphabets (so lines repeat and ties are
common), long pairs past the autojunk threshold (len(b) >= 200, with popular
lines), and hand-picked adversarial pairs.

Run from the repo root:

    uv run python rust/tests/watchstream/gen_seqmatch.py

Deterministic: a fixed seed, so re-running rewrites the same file.
"""

from __future__ import annotations

import difflib
import json
import random
from pathlib import Path

from standup.watchstream import _GitWatcher

OUT = Path(__file__).with_name("seqmatch_cases.json")
SEPS = ["\n", "\n", "\n", "\r\n", "\r", "\x0b", "\x0c", "\x1c", "\x85", " "]


def text(lines: list[str], rng: random.Random | None = None, trailing: bool = True) -> str:
    if rng is None:
        return "".join(l + "\n" for l in lines) if trailing else "\n".join(lines)
    out = "".join(l + rng.choice(SEPS) for l in lines)
    if lines and not trailing:
        out = out[:-1] if not out.endswith("\r\n") else out[:-2]
    return out


def case(old: str, new: str) -> dict:
    a, b = old.splitlines(), new.splitlines()
    m = difflib.SequenceMatcher(None, a, b)
    lm = m.find_longest_match(0, len(a), 0, len(b))
    added, removed = _GitWatcher._line_diff(old, new)
    return {
        "old": old, "new": new, "la": len(a), "lb": len(b),
        "longest": [lm.a, lm.b, lm.size],
        "blocks": [list(x) for x in m.get_matching_blocks()],
        "opcodes": [list(o) for o in m.get_opcodes()],
        "added": added, "removed": removed,
    }


def mutate(rng: random.Random, seq: list[str], alphabet: list[str]) -> list[str]:
    out = list(seq)
    for _ in range(rng.randint(0, max(1, len(out) // 3))):
        op = rng.random()
        if op < 0.35 and out:
            del out[rng.randrange(len(out))]
        elif op < 0.7:
            out.insert(rng.randint(0, len(out)), rng.choice(alphabet))
        elif out:
            out[rng.randrange(len(out))] = rng.choice(alphabet)
    return out


def main() -> None:
    rng = random.Random(20261203)
    cases: list[dict] = []

    # adversarial, by hand
    hand = [
        ("", ""), ("", "a\n"), ("a\n", ""), ("a\nb\n", "a\nb\n"),
        ("a\n-- sql comment\nb\n", "a\n++ bumped\nb\n"),
        ("---\n+++\n@@ -1 +1 @@\n", "--- a\n+++ b\n@@ -1 +1 @@\n"),
        ("x\n" * 5, "x\n" * 7), ("a\nb\nc\n", "c\nb\na\n"),
        ("ab\nacab\n", "acab\nab\n"), (" abcd\n", "abcd abcd\n"),
        ("\n\n\n", "\n\n"), ("a", "a\n"), ("a\r\nb\r\n", "a\nb\n"),
        ("a\x0bb\x0cc", "a\nb\nc"), ("café\n", "café\n"),
        ("one\ntwo\nthree\n", "zero\none\ntwo\nthree\nfour\n"),
        ("a\nb\na\nb\na\n", "b\na\nb\na\nb\n"),
    ]
    for old, new in hand:
        cases.append(case(old, new))

    # autojunk: exactly at, just under and past the threshold, with popular lines
    for n in (199, 200, 201, 250, 300, 400):
        b = ["{" if i % 3 == 0 else "}" if i % 3 == 1 else f"l{i}" for i in range(n)]
        a = mutate(rng, b, ["{", "}", "", "x", "y"])
        cases.append(case(text(a), text(b)))
        cases.append(case(text(b), text(a)))
    for _ in range(30):
        n = rng.randint(200, 420)
        alphabet = ["", "{", "}", "pass", "return x"] + [f"v{k}" for k in range(rng.randint(3, 60))]
        weights = [8, 4, 4, 2, 2] + [1] * (len(alphabet) - 5)
        b = rng.choices(alphabet, weights, k=n)
        a = mutate(rng, b, alphabet)
        if rng.random() < 0.5:
            a, b = b, a
        cases.append(case(text(a), text(b)))

    # random small pairs: tiny alphabets make long ties
    while len(cases) < 260:
        k = rng.randint(1, 5)
        alphabet = [chr(ord("a") + i) for i in range(k)] + ["", "-- x", "++ y"][: rng.randint(0, 3)]
        a = [rng.choice(alphabet) for _ in range(rng.randint(0, 25))]
        b = mutate(rng, a, alphabet) if rng.random() < 0.7 else \
            [rng.choice(alphabet) for _ in range(rng.randint(0, 25))]
        trailing = rng.random() < 0.8
        cases.append(case(text(a, rng, trailing), text(b, rng, rng.random() < 0.8)))

    matters = sum(
        difflib.SequenceMatcher(None, c["old"].splitlines(), c["new"].splitlines(),
                                autojunk=False).get_opcodes() != [tuple(o) for o in c["opcodes"]]
        for c in cases)
    print(f"{matters} cases where the autojunk heuristic changes the opcodes")
    OUT.write_text(json.dumps(cases, ensure_ascii=False, separators=(",", ":")) + "\n",
                   encoding="utf-8")
    print(f"{len(cases)} cases -> {OUT}")


if __name__ == "__main__":
    main()
