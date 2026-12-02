#!/usr/bin/env bash
# requires-bash: 4.0
set -u

# 1. Unquoted heredoc with variable, command, and arithmetic interpolation
proto="TLSv1.3"
port_offset=43
cat <<EOF > ./heredoc_out.txt
proto=$proto
port=$((400 + port_offset))
tag=$(printf '%s' "ok")
EOF
cat ./heredoc_out.txt

# 2. Process substitution <(cmd) as argument and stdin redirection + binary bytes
hex_bin() {
    printf '\xff\x00\xfe\x80\x01'
}
byte_cnt=$(wc -c < <(hex_bin) | tr -d ' ')
echo "bin_bytes=$byte_cnt"
cat <(printf 'alpha\n') <(printf 'beta\n') | tr 'a-z' 'A-Z'

# 3. Loop-level here-string preserved across body with inner redirection
allcookies=$'sid=123\nbigip=BIGIP_POOL\ncsrft=ok'
while true; do
    IFS='=' read -r cookiename cookievalue || break
    [[ -z "$cookiename" ]] && break
    if grep -Eq 'BIGIP' <<< "$cookievalue"; then
        echo "cookie_hit=$cookiename"
    else
        echo "cookie_skip=$cookiename"
    fi
done <<< "$allcookies"

# 4. Custom file descriptor R/W (<>) plus real loopback /dev/tcp mock socket
exec 5<> ./custom_fd.txt
printf 'fd_line_1\nfd_line_2\n' >&5
exec 5>&-
exec 5< ./custom_fd.txt
fd_out=$(cat <&5 | tr '\n' '|')
exec 5<&-
echo "fd=${fd_out%|}"

if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
s.listen(1)
with open("./tcp.port", "w") as f:
    f.write(str(s.getsockname()[1]))
c, _ = s.accept()
req = c.recv(64)
c.sendall(b"PONG:" + req)
c.close()
s.close()
' &
    srv_pid=$!
    while [[ ! -s ./tcp.port ]]; do :; done
    read -r tcp_port < ./tcp.port
    exec 5<>/dev/tcp/127.0.0.1/"$tcp_port"
    printf 'PING\n' >&5
    cat <&5 > ./tcp_reply.txt
    exec 5<&-
    wait "$srv_pid"
    tcp_reply=$(cat ./tcp_reply.txt)
    echo "dev_tcp=$tcp_reply"
fi
