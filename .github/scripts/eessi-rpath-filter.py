#!/usr/bin/env python3
"""Append patterns to the filter argument of an EasyBuild RPATH wrapper.

EasyBuild 5.3.1 and 5.4.0 invoke rpath_args.py as
$PYTHON_EXE -E -O -s -S <rpath_args.py> $CMD '<filter>' '<include>' "$@".
EasyBuild 5.4.1 and 5.4.2 invoke it as
"$RPATH_ARGS_PY" "$CMD" '<filter>' '<include>' "$@".
The include argument stays as the wrapper wrote it. Every wrapper in
the tree must match exactly one of those forms exactly once.
"""

import pathlib
import re
import sys

# rpath_wrapper_template.sh.in line 59 at easybuild-framework-v5.4.0
# (the 5.3.1 template is the same file). The log line on the previous
# line quotes the same words but ends in $(echo \"$@\"), so it does not match.
FORM_540 = re.compile(
    "\\$PYTHON_EXE -E -O -s -S (\\S+) \\$CMD '([^'\\n]*)' '([^'\\n]*)' \"\\$@\""
)
# rpath_wrapper_template.sh.in line 67 at easybuild-framework-v5.4.2
# (the 5.4.1 template is the same file). The log line uses $RPATH_ARGS_PY
# and '$CMD' without these quotes.
FORM_542 = re.compile(
    "\"\\$RPATH_ARGS_PY\" \"\\$CMD\" '([^'\\n]*)' '([^'\\n]*)' \"\\$@\""
)


def extend(existing, extra):
    parts = [part for part in existing.split(",") if part]
    for item in extra:
        if item not in parts:
            parts.append(item)
    return ",".join(parts)


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: eessi-rpath-filter.py WRAPPER_DIR FILTER")
    root = pathlib.Path(sys.argv[1])
    extra = [part for part in sys.argv[2].split(",") if part]
    if any(any(c in part for c in ("'", "\n", "\r", "\0")) for part in extra):
        raise SystemExit("rpath filter pattern cannot be embedded in the wrapper")

    wrappers = []
    skipped = []
    for path in sorted(root.rglob("*")):
        if not path.is_file() or path.name == "rpath_args.py":
            continue
        try:
            text = path.read_text()
        except UnicodeDecodeError:
            raise SystemExit(f"rpath wrapper is not text: {path}")
        n540 = sum(1 for _ in FORM_540.finditer(text))
        n542 = sum(1 for _ in FORM_542.finditer(text))
        if n540 == 0 and n542 == 0:
            skipped.append(path)
            continue
        if not ((n540 == 1 and n542 == 0) or (n540 == 0 and n542 == 1)):
            raise SystemExit(f"expected exactly one known rpath form in {path}")
        wrappers.append((path, text, n540 == 1))

    if not wrappers:
        raise SystemExit("no rpath wrapper was rewritten")
    if skipped:
        raise SystemExit(f"rpath wrapper did not match a known form: {skipped[0]}")

    for path, text, is_540 in wrappers:
        if is_540:

            def repl(match, extra=extra):
                filt = extend(match.group(2), extra)
                script = match.group(1)
                include = match.group(3)
                return (
                    f"$PYTHON_EXE -E -O -s -S {script} $CMD '{filt}' '{include}' \"$@\""
                )

            new, count = FORM_540.subn(repl, text)
        else:

            def repl(match, extra=extra):
                filt = extend(match.group(1), extra)
                include = match.group(2)
                return f"\"$RPATH_ARGS_PY\" \"$CMD\" '{filt}' '{include}' \"$@\""

            new, count = FORM_542.subn(repl, text)
        if count != 1:
            raise SystemExit(f"filter not rewritten in {path}")
        path.write_text(new)

    print(f"rewrote {len(wrappers)} rpath wrappers")
    print("exactly one known form matched in every wrapper")


if __name__ == "__main__":
    main()
