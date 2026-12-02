#!/bin/bash
# Mosh: the mobile shell
# Copyright 2012 Keith Winstein
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU General Public License as published by
# the Free Software Foundation, either version 3 of the License, or
# (at your option) any later version.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU General Public License for more details.
#
# You should have received a copy of the GNU General Public License
# along with this program.  If not, see <http://www.gnu.org/licenses/>.
#
# In addition, as a special exception, the copyright holders give
# permission to link the code of portions of this program with the
# OpenSSL library under certain conditions as described in each
# individual source file, and distribute linked combinations including
# the two.
#
# You must obey the GNU General Public License in all respects for all
# of the code used other than OpenSSL. If you modify file(s) with this
# exception, you may extend this exception to your version of the
# file(s), but you are not obligated to do so. If you do not wish to do
# so, delete this exception statement from your version. If you delete
# this exception statement from all source files in the program, then
# also delete it here.
#
#
# Ported from: (new; test tooling for the Windows mosh-server, PLAN 7.1)
#
# The Windows mosh-server.exe (cross-built for x86_64-pc-windows-gnu) run
# under Wine, driven by the unmodified upstream mosh-client 1.4.0 from PATH
# through tools/udp-impair, in a tmux pane:
#   1. bootstrap: `mosh-server.exe new` prints MOSH CONNECT, the banner and
#      "[mosh-server detached, pid = N]", and exits 0 while the detached copy
#      keeps the session;
#   2. a typed line reaches the program in the pseudoconsole and its output
#      reaches the client (10% loss, 50 ms delay, 5% reordering);
#   3. a 6 s blackout: a line typed during it arrives afterwards;
#   4. roaming: the proxy rebinds, so the server sees a new client port;
#   5. the program exits: the client prints "[mosh is exiting.]" and the
#      detached server process is gone.
#   6. negative: a wrong key gets no session (the client never draws output).
# The program is tests/src/bin/conpty-echo.rs, not cmd.exe: under Wine 9 a
# program in a pseudoconsole gets no console standard handles (see that
# file). Wine is not Windows: this proves the server's logic, not Windows'
# ConPTY or Windows OpenSSH (README "Windows server" has the manual steps).
#
# Skips (exit 0, "SKIPPED") without wine64, the x86_64-pc-windows-gnu target
# and its linker, tmux, or mosh-client. UDP ports 61700-61799.

set -u
cd "$(dirname "$0")/.."
root=$PWD
export PATH="$HOME/.cargo/bin:$PATH"

skip() { echo "windows-server-wine: SKIPPED: $*"; exit 0; }
wine=$(command -v wine64 || true)
[ -x /usr/lib/wine/wine64 ] && wine=/usr/lib/wine/wine64
[ -n "$wine" ] || skip "wine64 not installed"
command -v x86_64-w64-mingw32-gcc >/dev/null || skip "mingw linker x86_64-w64-mingw32-gcc not installed"
rustup target list --installed 2>/dev/null | grep -qx x86_64-pc-windows-gnu || skip "rust target x86_64-pc-windows-gnu not installed"
command -v tmux >/dev/null || skip "tmux not installed"
command -v mosh-client >/dev/null || skip "upstream mosh-client not on PATH"
# Wine 9.0 aborts with "free(): invalid pointer" when /run/user/<uid> is missing.
[ -d "/run/user/$(id -u)" ] || skip "/run/user/$(id -u) missing (Wine 9.0 aborts without it)"

cargo build -q --release --target x86_64-pc-windows-gnu -p mosh --bin mosh-server -p mosh-tests --bin conpty-echo || exit 1
cargo build -q --release -p mosh-tools --bin udp-impair || exit 1
win=$root/target/x86_64-pc-windows-gnu/release
work=$(mktemp -d)
export WINEPREFIX=${WINEPREFIX:-$root/target/wine-prefix} WINEDEBUG=-all
T="tmux -L mosh-rs-wine"
proxy_pid=
cleanup() {
    $T kill-server 2>/dev/null
    [ -n "$proxy_pid" ] && kill "$proxy_pid" 2>/dev/null
    wineserver -k 2>/dev/null
    rm -rf "$work"
}
trap cleanup EXIT
fail() { echo "windows-server-wine: FAIL: $*"; echo "--- screen:"; $T capture-pane -p -t m 2>/dev/null; exit 1; }
wait_screen() { # pattern, seconds
    for _ in $(seq 1 $(($2 * 4))); do
        $T capture-pane -p -t m 2>/dev/null | grep -q -- "$1" && return 0
        sleep 0.25
    done
    return 1
}
ctl() { echo "$1" | timeout 2 nc -u -w1 127.0.0.1 61702 >/dev/null 2>&1 || python3 -c "import socket,sys;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.settimeout(2);s.sendto(sys.argv[1].encode(),('127.0.0.1',61702));print(s.recv(200).decode())" "$1"; }
server_alive() { pgrep -f 'mosh-server.exe' >/dev/null; }

[ -d "$WINEPREFIX" ] || "$wine" wineboot -i >/dev/null 2>&1
wineserver -k 2>/dev/null

# 1. bootstrap
echo "== bootstrap"
echo_exe=$(winepath -w "$win/conpty-echo.exe" 2>/dev/null)
timeout 60 "$wine" "$win/mosh-server.exe" new -p 61701 -- "$echo_exe" >"$work/out" 2>"$work/err"
rc=$?
sed 's/ [A-Za-z0-9/+]\{22\}$/ <key>/' "$work/out"; cat "$work/err"
[ $rc -eq 0 ] || fail "mosh-server.exe new exited $rc"
grep -Eq '^MOSH CONNECT 61701 [A-Za-z0-9/+]{22}$' "$work/out" || fail "no MOSH CONNECT line"
grep -Eq '^\[mosh-server detached, pid = [0-9]+\]$' "$work/err" || fail "no detached message"
server_alive || fail "detached server not running after the first process exited"
key=$(awk '/MOSH CONNECT/{print $4}' "$work/out")

"$root/target/release/udp-impair" --listen 127.0.0.1:61700 --target 127.0.0.1:61701 --control 127.0.0.1:61702 \
    --loss 0.10 --delay-ms 50 --reorder 0.05 --seed 7 >"$work/proxy" 2>&1 &
proxy_pid=$!
sleep 0.5

# 6 (first, while the real session waits). wrong key: nothing drawn, client gives up only on quit.
echo "== wrong key"
bad=AAAAAAAAAAAAAAAAAAAAAA
$T new-session -d -s bad -x 80 -y 24 "env LANG=C.UTF-8 LC_ALL=C.UTF-8 TERM=xterm-256color MOSH_KEY=$bad mosh-client 127.0.0.1 61701; sleep 60"
sleep 4
$T capture-pane -p -t bad | grep -q 'conpty-echo ready' && fail "wrong key got a session"
$T kill-session -t bad

# 2. session through the proxy
echo "== session"
$T new-session -d -s m -x 100 -y 30 "env LANG=C.UTF-8 LC_ALL=C.UTF-8 TERM=xterm-256color MOSH_KEY=$key mosh-client 127.0.0.1 61700; echo CLIENT_EXIT=\$?; sleep 600"
wait_screen 'conpty-echo ready' 20 || fail "program output never reached the client"
$T send-keys -t m 'line one' Enter
wait_screen 'echo: line one' 20 || fail "typed line not echoed"

# 3. network loss
echo "== blackout 6 s"
ctl "blackout 6000"
sleep 1
$T send-keys -t m 'line two' Enter
sleep 6
wait_screen 'echo: line two' 30 || fail "line typed during the blackout never arrived"

# 4. roaming
echo "== roaming (new client source port)"
ctl rebind
$T send-keys -t m 'line three' Enter
wait_screen 'echo: line three' 30 || fail "no output after the client address changed"

# 5. exit
echo "== program exit"
$T send-keys -t m 'exit 3' Enter
wait_screen 'CLIENT_EXIT=0' 30 || fail "client did not exit after the program exited"
$T capture-pane -p -t m | grep -q 'mosh is exiting' || fail "no [mosh is exiting.]"
for _ in $(seq 1 40); do server_alive || break; sleep 0.25; done
server_alive && fail "server still running after the session ended"

echo "--- final screen:"; $T capture-pane -p -t m | grep -v '^$'
echo "--- proxy:"; ctl stats
echo "windows-server-wine: PASS"
