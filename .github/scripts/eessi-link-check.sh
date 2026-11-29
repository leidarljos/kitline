#!/bin/bash
# Compat loader table and the EESSI 2026.06 PT_INTERP / DT_RPATH check.
#
#   eessi-link-check.sh --self-test
#   eessi-link-check.sh ARCH BINARY
#
# The EESSI compiler records the interpreter. This script does not
# call patchelf and does not pass -dynamic-linker. The table below
# is the path the check expects; a change that sets the interpreter
# has to use eessi_expected_interp so the recorded path cannot drift.

set -euo pipefail

EESSI_VERSION=2026.06

# Relative to compat/linux/${arch}. x86_64 records
# lib64/ld-linux-x86-64.so.2. aarch64 records
# lib/ld-linux-aarch64.so.1. Equality is against the path readelf
# prints. realpath -m follows the libdir symlink and would miss it.
eessi_compat_loader() {
  case "$1" in
    x86_64) printf '%s\n' 'lib64/ld-linux-x86-64.so.2' ;;
    aarch64) printf '%s\n' 'lib/ld-linux-aarch64.so.1' ;;
    *) printf '%s\n' "unsupported arch '$1'" >&2; return 1 ;;
  esac
}

eessi_expected_interp() {
  local arch=$1
  local loader
  loader=$(eessi_compat_loader "$arch") || return 1
  printf '%s\n' "/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/${arch}/${loader}"
}

# DT_RPATH is the tag the EasyBuild rpath wrapper writes
# (--disable-new-dtags). ld.so uses DT_RPATH only when DT_RUNPATH
# is absent. The buildenv wrapper's include list is the
# host_injections directories, the buildenv lib and lib64
# directories, and the literals $ORIGIN, $ORIGIN/../lib, and
# $ORIGIN/../lib64. Every other absolute -L directory that
# survives the filter is appended. An entry is accepted when it
# is one of those three literals, or a canonical path under the
# EESSI 2026.06 software, compat, or host_injections tree for
# this architecture. A /tmp entry is rejected.
eessi_under() {
  local entry=$1 prefix=$2
  if [ "$entry" = "$prefix" ]; then
    return 0
  fi
  case "$entry" in
    "$prefix"/*) return 0 ;;
  esac
  return 1
}

eessi_origin_literal() {
  case "$1" in
    '$ORIGIN'|'$ORIGIN/../lib'|'$ORIGIN/../lib64') return 0 ;;
  esac
  return 1
}

eessi_link_check() {
  local arch=$1
  local hdr=$2
  local dyn=$3
  local line interp="" interp_n=0
  local rpath="" rpath_n=0 runpath_n=0
  local entry rest canon matched more lex
  local -a prefixes
  local prefix pcanon entries=0
  local expected_interp

  expected_interp=$(eessi_expected_interp "$arch") || return 1
  prefixes=(
    "/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/software/linux/${arch}"
    "/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/${arch}"
    "/cvmfs/software.eessi.io/host_injections/${EESSI_VERSION}/software/linux/${arch}"
  )

  interp_n=0
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      *'[Requesting program interpreter: '*)
        interp_n=$((interp_n + 1))
        interp=${line#*[Requesting program interpreter: }
        interp=${interp%]*}
        ;;
    esac
  done < <(printf '%s\n' "$hdr")
  if [ "$interp_n" -ne 1 ]; then
    printf '%s\n' "PT_INTERP count is $interp_n" >&2
    return 1
  fi
  case "$interp" in
    *..*) printf '%s\n' "PT_INTERP contains .." >&2; return 1 ;;
  esac
  if [ "$interp" != "$expected_interp" ]; then
    printf '%s\n' "PT_INTERP '$interp' is not the compat loader" >&2
    return 1
  fi

  rpath_n=0
  runpath_n=0
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      *'(RUNPATH)'*)
        runpath_n=$((runpath_n + 1))
        ;;
      *'(RPATH)'*)
        rpath_n=$((rpath_n + 1))
        case "$line" in
          *'Library rpath: ['*']'*)
            rpath=${line#*Library rpath: [}
            rpath=${rpath%]*}
            ;;
          *)
            printf '%s\n' "DT_RPATH line has no Library rpath value" >&2
            return 1
            ;;
        esac
        ;;
    esac
  done < <(printf '%s\n' "$dyn")
  if [ "$runpath_n" -ne 0 ]; then
    printf '%s\n' "DT_RUNPATH is present" >&2
    return 1
  fi
  if [ "$rpath_n" -ne 1 ]; then
    printf '%s\n' "DT_RPATH count is $rpath_n" >&2
    return 1
  fi
  if [ -z "$rpath" ]; then
    printf '%s\n' "DT_RPATH is empty" >&2
    return 1
  fi

  rest=$rpath
  entries=0
  while :; do
    case "$rest" in
      *:*)
        entry=${rest%%:*}
        rest=${rest#*:}
        more=1
        ;;
      *)
        entry=$rest
        rest=
        more=0
        ;;
    esac
    if [ -z "$entry" ]; then
      printf '%s\n' "DT_RPATH has an empty entry" >&2
      return 1
    fi
    entries=$((entries + 1))
    if eessi_origin_literal "$entry"; then
      if [ "$more" = 0 ]; then
        break
      fi
      continue
    fi
    case "$entry" in
      *..*) printf '%s\n' "DT_RPATH entry contains ..: $entry" >&2; return 1 ;;
    esac
    lex=$(realpath -sm -- "$entry")
    if [ "$entry" != "$lex" ]; then
      printf '%s\n' "DT_RPATH entry is not canonical: $entry" >&2
      return 1
    fi
    matched=0
    for prefix in "${prefixes[@]}"; do
      if eessi_under "$entry" "$prefix"; then
        matched=1
        canon=$(realpath -m -- "$entry")
        pcanon=$(realpath -m -- "$prefix")
        if ! eessi_under "$canon" "$pcanon"; then
          printf '%s\n' "DT_RPATH entry resolves outside the EESSI tree: $entry" >&2
          return 1
        fi
        break
      fi
    done
    if [ "$matched" -ne 1 ]; then
      printf '%s\n' "DT_RPATH entry is outside the EESSI tree: $entry" >&2
      return 1
    fi
    if [ "$more" = 0 ]; then
      break
    fi
  done
  if [ "$entries" -lt 1 ]; then
    printf '%s\n' "DT_RPATH has no entries" >&2
    return 1
  fi
  return 0
}

eessi_self_test() {
  local arch loader interp got swapped_loader
  local tree compat inj be gcccore good listed realistic
  local hdr bad both

  got=$(eessi_compat_loader x86_64)
  if [ "$got" != 'lib64/ld-linux-x86-64.so.2' ]; then
    printf '%s\n' "x86_64 loader is '$got'" >&2
    exit 1
  fi
  got=$(eessi_compat_loader aarch64)
  if [ "$got" != 'lib/ld-linux-aarch64.so.1' ]; then
    printf '%s\n' "aarch64 loader is '$got'" >&2
    exit 1
  fi
  got=$(eessi_expected_interp x86_64)
  if [ "$got" != "/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/x86_64/lib64/ld-linux-x86-64.so.2" ]; then
    printf '%s\n' "x86_64 interp is '$got'" >&2
    exit 1
  fi
  got=$(eessi_expected_interp aarch64)
  if [ "$got" != "/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/aarch64/lib/ld-linux-aarch64.so.1" ]; then
    printf '%s\n' "aarch64 interp is '$got'" >&2
    exit 1
  fi
  if eessi_compat_loader riscv64 >/dev/null 2>&1; then
    printf '%s\n' "accepted riscv64" >&2
    exit 1
  fi

  expect_fail() {
    if eessi_link_check "$1" "$2" "$3" 2>/dev/null; then
      printf '%s\n' "accepted $4" >&2
      exit 1
    fi
  }
  dyn_rpath() {
    printf '%s\n' \
      " 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]" \
      " 0x000000000000000f (RPATH)              Library rpath: [$1]" \
      " 0x0000000000000000 (NULL)               0x0"
  }
  dyn_runpath_only() {
    printf '%s\n' \
      " 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]" \
      " 0x000000000000001d (RUNPATH)            Library runpath: [$1]" \
      " 0x0000000000000000 (NULL)               0x0"
  }
  # shellcheck disable=SC2016
  origin='$ORIGIN'
  origin_lib='$ORIGIN/../lib'
  origin_lib64='$ORIGIN/../lib64'
  origin_bad='$ORIGIN/../../tmp'
  for arch in x86_64 aarch64; do
    loader=$(eessi_compat_loader "$arch")
    interp=$(eessi_expected_interp "$arch")
    case "$interp" in
      */"$loader") ;;
      *)
        printf '%s\n' "interp does not end in the table entry" >&2
        exit 1
        ;;
    esac
    hdr="      [Requesting program interpreter: ${interp}]"
    tree="/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/software/linux/${arch}"
    compat="/cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/${arch}"
    inj="/cvmfs/software.eessi.io/host_injections/${EESSI_VERSION}/software/linux/${arch}"
    be="${tree}/generic/software/buildenv/default-foss-2026.1"
    gcccore="${tree}/generic/software/GCCcore/15.2.0/lib64"
    good="${tree}/generic"
    listed="${inj}/generic/rpath_overrides/OpenMPI/system-GCC/lib"
    listed="${listed}:${inj}/generic/rpath_overrides/OpenMPI/system-GCC/lib64"
    listed="${listed}:${inj}/generic/rpath_overrides/OpenMPI/system/lib"
    listed="${listed}:${inj}/generic/rpath_overrides/OpenMPI/system/lib64"
    listed="${listed}:${be}/lib:${be}/lib64"
    listed="${listed}:${origin}:${origin_lib}:${origin_lib64}"
    realistic="${listed}:${gcccore}"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "/cvmfs/softwareXeessi.io/versions/${EESSI_VERSION}/software/linux/${arch}/generic/lib")" "softwareX"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/../../tmp/evil")" "dotdot"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/../../../../../../../tmp/evil")" "dotdot long"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${gcccore}:/tmp/evil")" "tmp entry"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${listed}:/tmp/rustcABCDEF/raw-dylibs:${gcccore}")" "rustc tmp"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${good}:/tmp/evil")" "second entry"
    bad="      [Requesting program interpreter: /cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/${arch}/not-the-loader]"
    expect_fail "$arch" "$bad" "$(dyn_rpath "$gcccore")" "foreign interpreter"
    case "$arch" in
      x86_64) swapped_loader='lib/ld-linux-x86-64.so.2' ;;
      aarch64) swapped_loader='lib64/ld-linux-aarch64.so.1' ;;
    esac
    bad="      [Requesting program interpreter: /cvmfs/software.eessi.io/versions/${EESSI_VERSION}/compat/linux/${arch}/${swapped_loader}]"
    expect_fail "$arch" "$bad" "$(dyn_rpath "$gcccore")" "swapped libdir"
    expect_fail "$arch" "$hdr" "$(dyn_runpath_only "$gcccore")" "RUNPATH only"
    both=$(printf '%s\n' \
      " 0x000000000000000f (RPATH)              Library rpath: [${gcccore}]" \
      " 0x000000000000001d (RUNPATH)            Library runpath: [${gcccore}]")
    expect_fail "$arch" "$hdr" "$both" "RPATH and RUNPATH"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${origin_lib}:${origin_bad}")" "origin escape"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/./lib")" "dot slash"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${tree}X/generic/lib")" "arch suffix"
    expect_fail "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/software/ScaLAPACK/2.2.2-gompi-2026.1-fb/lib/../lib64")" "lib dotdot"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "${origin_lib}:${gcccore}")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "$realistic")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "${gcccore}:${compat}/lib64")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/software/ScaLAPACK/2.2.2-gompi-2026.1-fb/lib64")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "${tree}/generic/lib")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "$good")"
    eessi_link_check "$arch" "$hdr" "$(dyn_rpath "${good}:${good}")"
  done
}

if [ "$#" -eq 1 ] && [ "$1" = "--self-test" ]; then
  eessi_self_test
  exit 0
fi
if [ "$#" -eq 2 ]; then
  hdr=$(readelf -lW "$2")
  dyn=$(readelf -dW "$2")
  eessi_link_check "$1" "$hdr" "$dyn"
  exit 0
fi
printf '%s\n' "usage: eessi-link-check.sh --self-test | ARCH BINARY" >&2
exit 1
