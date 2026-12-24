#!/usr/bin/env python3
"""Render the EasyBuild 5.4.0 and 5.4.2 rpath wrapper templates and rewrite them.

prepare_rpath_wrappers fills the .sh.in with Python percent substitution.
The 5.3.1 template is the 5.4.0 file. The 5.4.1 template is the 5.4.2 file.
"""

import hashlib
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
FILTER = HERE / "eessi-rpath-filter.py"
FIXTURES = HERE / "fixtures"
SHA256 = {
    "rpath_wrapper_template-5.4.0.sh.in": (
        "d3c9e6e18b06606cddb5ebdf55cebd9616b0114b70108a74ef97f3251681cfbe"
    ),
    "rpath_wrapper_template-5.4.2.sh.in": (
        "335acfa144eabea616d8efc1bb9ff1ebe26fdd31bd3c6b925d8e5c844ebe4a4f"
    ),
}
ARGS_PY = "${TOPDIR}/../rpath_args.py"
INCLUDE = "$ORIGIN,$ORIGIN/../lib,$ORIGIN/../lib64"
EXTRA = r"/lib.*,/usr.*,/tmp/.*,.*/\.\./.*,/workspace/target/.*"


def fail(message):
    print(message, file=sys.stderr)
    raise SystemExit(1)


def baked_filter():
    """The filter prepare_rpath_wrappers builds when rpath-filter is unset."""
    stubs = [".*/lib(64)?/stubs/?", ".*/stubs/lib(64)?/?"]
    return ",".join(["/lib.*", "/usr.*"] + [f"{item}.*" for item in stubs])


def extend(existing, extra):
    parts = [part for part in existing.split(",") if part]
    for item in extra.split(","):
        if item and item not in parts:
            parts.append(item)
    return ",".join(parts)


def render(template, wrapper_dir):
    return template % {
        "orig_cmd": "/usr/bin/gcc",
        "python": "/usr/bin/python3",
        "rpath_args_py": ARGS_PY,
        "rpath_filter": baked_filter(),
        "rpath_include": INCLUDE,
        "rpath_wrapper_log": "/dev/null",
        "wrapper_dir": wrapper_dir,
    }


def call_540(rpath_filter):
    return (
        f"$PYTHON_EXE -E -O -s -S {ARGS_PY} $CMD '{rpath_filter}' '{INCLUDE}' \"$@\""
    )


def call_542(rpath_filter):
    return f"\"$RPATH_ARGS_PY\" \"$CMD\" '{rpath_filter}' '{INCLUDE}' \"$@\""


def run_filter(root, extra=EXTRA):
    return subprocess.run(
        [sys.executable, str(FILTER), str(root), extra],
        text=True,
        capture_output=True,
    )


def expect_rewrite(root, rendered, old_call, new_call):
    if rendered.count(old_call) != 1:
        fail(f"rendered wrapper does not contain one invocation: {root}")
    proc = run_filter(root)
    if proc.returncode != 0:
        fail(proc.stderr or proc.stdout or f"rewrite failed in {root}")
    out = proc.stdout
    if out != (
        "rewrote 1 rpath wrappers\n"
        "exactly one known form matched in every wrapper\n"
    ):
        fail(f"unexpected rewrite output in {root}: {out!r}")
    expected = rendered.replace(old_call, new_call, 1)
    got = (root / "gcc_wrapper" / "gcc").read_text()
    if got != expected:
        fail(f"rewritten wrapper differs from the rendered template: {root}")


def main():
    templates = {}
    for name, digest in SHA256.items():
        path = FIXTURES / name
        got = hashlib.sha256(path.read_bytes()).hexdigest()
        if got != digest:
            fail(f"{name} sha256 is {got}")
        templates[name] = path.read_text()

    filt = baked_filter()
    extended = extend(filt, EXTRA)
    old_540 = call_540(filt)
    new_540 = call_540(extended)
    old_542 = call_542(filt)
    new_542 = call_542(extended)

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for invalid in ("bad\nvalue", "bad\rvalue", "bad'value"):
            proc = run_filter(tmp, invalid)
            if proc.returncode == 0 or "cannot be embedded" not in proc.stderr:
                fail("an unsafe filter reached wrapper discovery")

        rendered = {}
        for name, call_old, call_new in (
            ("rpath_wrapper_template-5.4.0.sh.in", old_540, new_540),
            ("rpath_wrapper_template-5.4.2.sh.in", old_542, new_542),
        ):
            root = tmp / name
            wrapper_dir = str(root / "gcc_wrapper")
            text = render(templates[name], wrapper_dir)
            dest = root / "gcc_wrapper" / "gcc"
            dest.parent.mkdir(parents=True)
            dest.write_text(text)
            rendered[name] = text
            expect_rewrite(root, text, call_old, call_new)

        both = tmp / "both"
        (both / "gcc_wrapper").mkdir(parents=True)
        (both / "gxx_wrapper").mkdir()
        (both / "gcc_wrapper" / "gcc").write_text(rendered["rpath_wrapper_template-5.4.0.sh.in"])
        (both / "gxx_wrapper" / "g++").write_text(rendered["rpath_wrapper_template-5.4.2.sh.in"])
        proc = run_filter(both)
        if proc.returncode != 0 or proc.stdout != (
            "rewrote 2 rpath wrappers\n"
            "exactly one known form matched in every wrapper\n"
        ):
            fail(f"mixed tree was not rewritten: {proc.returncode} {proc.stdout!r} {proc.stderr!r}")
        gcc = (both / "gcc_wrapper" / "gcc").read_text()
        gxx = (both / "gxx_wrapper" / "g++").read_text()
        if old_540 in gcc or new_540 not in gcc or old_542 in gcc:
            fail("5.4.0 wrapper in the mixed tree was not rewritten on its own form")
        if old_542 in gxx or new_542 not in gxx or old_540 in gxx:
            fail("5.4.2 wrapper in the mixed tree was not rewritten on its own form")

        bad = tmp / "bad"
        (bad / "gcc_wrapper").mkdir(parents=True)
        original = "rpath_args.py $CMD '/lib.*,/usr.*'\n"
        (bad / "gcc_wrapper" / "gcc").write_text(original)
        proc = run_filter(bad, "/tmp/.*")
        if proc.returncode == 0 or "no rpath wrapper was rewritten" not in proc.stderr:
            fail(f"a wrapper matching neither form was accepted: {proc.returncode} {proc.stderr!r}")
        if (bad / "gcc_wrapper" / "gcc").read_text() != original:
            fail("a wrapper matching neither form was modified")

        newline = tmp / "newline"
        (newline / "gcc_wrapper").mkdir(parents=True)
        original = call_540("foo\nbar")
        (newline / "gcc_wrapper" / "gcc").write_text(original)
        proc = run_filter(newline)
        if proc.returncode != 1 or "no rpath wrapper was rewritten" not in proc.stderr:
            fail(f"a newline inside the filter quotes was accepted: {proc.returncode} {proc.stderr!r}")
        if (newline / "gcc_wrapper" / "gcc").read_text() != original:
            fail("a newline inside the filter quotes was modified")

        mixed = tmp / "mixed-file"
        (mixed / "gcc_wrapper").mkdir(parents=True)
        blob = old_540 + "\n" + old_542 + "\n"
        (mixed / "gcc_wrapper" / "gcc").write_text(blob)
        proc = run_filter(mixed)
        if proc.returncode == 0 or "expected exactly one known rpath form" not in proc.stderr:
            fail(f"a wrapper matching both forms was accepted: {proc.returncode} {proc.stderr!r}")
        if (mixed / "gcc_wrapper" / "gcc").read_text() != blob:
            fail("a wrapper matching both forms was modified")

        partial = tmp / "partial"
        (partial / "gcc_wrapper").mkdir(parents=True)
        (partial / "other").mkdir()
        (partial / "gcc_wrapper" / "gcc").write_text(rendered["rpath_wrapper_template-5.4.0.sh.in"])
        (partial / "other" / "note").write_text("not a wrapper\n")
        proc = run_filter(partial)
        if proc.returncode == 0 or "did not match a known form" not in proc.stderr:
            fail(f"a tree with an unmatched file was accepted: {proc.returncode} {proc.stderr!r}")
        if (partial / "gcc_wrapper" / "gcc").read_text() != rendered["rpath_wrapper_template-5.4.0.sh.in"]:
            fail("a partial tree was rewritten")

    print("rpath filter self-test passed")


if __name__ == "__main__":
    main()
