#!/usr/bin/env python3
"""Append patterns to the filter argument of an EasyBuild 5.4.2 RPATH wrapper.

The invocation in easybuild/scripts/rpath_wrapper_template.sh.in is
"$RPATH_ARGS_PY" "$CMD" '<filter>' '<include>'. The include argument
stays as the wrapper wrote it.
"""

import pathlib
import re
import sys


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: eessi-rpath-filter.py WRAPPER_DIR FILTER")
    root = pathlib.Path(sys.argv[1])
    extra = [part for part in sys.argv[2].split(",") if part]
    if any("'" in part or "\n" in part for part in extra):
        raise SystemExit("rpath filter pattern cannot be embedded in the wrapper")
    pat = re.compile(r""""\$RPATH_ARGS_PY" "\$CMD" '([^']*)'""")
    changed = 0
    for path in root.rglob("*"):
        if not path.is_file() or path.name == "rpath_args.py":
            continue
        text = path.read_text()
        if pat.search(text) is None:
            continue

        def repl(match, extra=extra):
            parts = [part for part in match.group(1).split(",") if part]
            for item in extra:
                if item not in parts:
                    parts.append(item)
            return "\"$RPATH_ARGS_PY\" \"$CMD\" '" + ",".join(parts) + "'"

        new, count = pat.subn(repl, text)
        if count == 0:
            raise SystemExit(f"filter not rewritten in {path}")
        path.write_text(new)
        changed += 1
    if changed == 0:
        raise SystemExit("no rpath wrapper was rewritten")
    print(f"rewrote {changed} rpath wrappers")


if __name__ == "__main__":
    main()
