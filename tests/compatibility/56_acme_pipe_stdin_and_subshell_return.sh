#!/usr/bin/env bash
set -u

# 1. Piped function running non-reading $(...) probe before reading stdin (_h2b pattern)
filter_after_probe() {
  local probe
  probe="$(printf 'ignore-me' >/dev/null; echo ok)"
  if [ "$probe" = "ok" ]; then
    tr 'a-z' 'A-Z'
  fi
}
echo "hello world" | filter_after_probe

# 2. Piped function with output-only redirect > file preserving stdin (_strip_blank_lines pattern)
strip_blanks() {
  local tab
  tab="$(printf '\t')"
  sed "/^[ ${tab}]*$/d"
}
printf 'line1\n\nline2\n   \nline3\n' | strip_blanks > ./stripped_out.txt
cat ./stripped_out.txt
rm -f ./stripped_out.txt

# 3. Piped function running non-reading command before cat
cat_after_check() {
  if true >/dev/null 2>&1; then
    cat
  fi
}
printf 'piped-payload\n' | cat_after_check

# 4. Subshell ( ...; return $rc ) inside helper function
subshell_ret() {
  local flag="$1"
  (
    if [ "$flag" = "fail" ]; then
      return 7
    fi
    echo "subshell-ok"
    return 0
  )
  return $?
}
subshell_ret ok
echo "rc_ok=$?"
subshell_ret fail
echo "rc_fail=$?"
