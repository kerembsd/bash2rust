#!/usr/bin/env bash
# requires-bash: 4.0
set -u

# 1. declare -i / local -i arithmetic variables and caller isolation
declare -i gcount=10
gcount="gcount + 5"
echo "gcount=$gcount"

callee_local_scope() {
    local ret=""
    local -i i=0
    if true; then
        ret=""
    fi
    i=$(( i + 1 ))
    echo "callee:$i:$ret"
}

caller_local_scope() {
    local -i ret=7
    callee_local_scope
    echo "caller_ret=$ret"
}
caller_local_scope

# 2. read into indexed array elements (read arr[idx])
unset slots pair
read -r slots[0] slots[1] slots[2] <<< "tls13 aes256 sha384"
IFS=: read -r pair[2] pair[5] <<< "kx:ecdh"
echo "slots=${slots[0]}|${slots[1]}|${slots[2]}"
echo "pair=${pair[2]}|${pair[5]}"

# 3. Indexed array element append (arr[idx]+=)
kx=("Kx=ECDH")
kx[0]+=" 253"
kx[1]+="Kx=RSA"
kx[1]+=" 2048"
echo "kx0=${kx[0]}"
echo "kx1=${kx[1]}"

# 4. Anchored pattern replacement & trimming with bracket classes
ciphers="TLS_RSA_WITH_AES_128_CBC_SHA,TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384"
norm="${ciphers/#TLS_/X_}"
norm="${norm/%_SHA384/_S384}"
echo "norm=$norm"

code="xc0,x2f"
echo "trim1=${code#*,}"
echo "trim2=${code%%,*}"

token="A9_ok"
[[ "$token" == [[:alpha:]][[:digit:]]_[[:lower:]]* ]] && echo "posix_glob=yes"

# 5. ERE with leading literal closing bracket ^[[]... in [[ =~ ]]
header="[TLS_1_3]"
if [[ "$header" =~ ^[][A-Z0-9_]+$ ]]; then
    echo "ere_bracket=match:${BASH_REMATCH[0]}"
else
    echo "ere_bracket=miss"
fi
