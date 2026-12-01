#!/usr/bin/env bash
set -u

# 1. Indirect/nested variable expansion inside $((...)) (_math pattern)
_math() {
  _m_opts="$@"
  printf "%s" "$(($_m_opts))"
}
echo "math1=$(_math 40 + 2)"
echo "math2=$(_math 0 + 1)"
idx=0
idx=$(_math "$idx" + 1)
idx=$(_math "$idx" \* 3 + 4)
echo "idx=$idx"

# 2. Default IFS=" \t\n" and save/restore preserving space splitting
_save_ifs="$IFS"
IFS=" "
IFS="$_save_ifs"
words="alpha beta gamma"
out=""
for w in $words; do
  out="${out}${w},"
done
echo "words=$out"

# 3. Unquoted $VAR in command-name position word-splitting
_cmd="printf %s:%s\n"
$_cmd left right

_empty=""
$_empty
echo "empty_rc=$?"

# 4. eval with stdout/stderr redirections and type builtin
if eval 'type definitely_missing_cmd_xyz_55' >/dev/null 2>&1; then
  echo "exists=yes"
else
  echo "exists=no rc=$?"
fi
if eval 'type printf' >/dev/null 2>&1; then
  echo "printf_exists=yes"
fi
