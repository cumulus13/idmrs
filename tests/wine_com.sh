#!/bin/bash
# End-to-end test of idmrs.exe against a fake IDM (out-of-process COM server) under Wine.
#   cargo build --release --target x86_64-pc-windows-gnu && tests/wine_com.sh [path/to/idmrs.exe]
# Needs: wine, mingw-w64, mingw-w64-tools (widl), libwine-dev, curl.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
EXE=${1:-$ROOT/target/x86_64-pc-windows-gnu/release/idmrs.exe}
WINE=$(command -v wine64 || command -v wine || echo /usr/lib/wine/wine64)
SRC=$ROOT/tests/fake_idm
export WINEDEBUG=-all
fail=0
check() { if grep -qF -- "$2" <<<"$3"; then echo "ok   $1"; else echo "FAIL $1"; echo "     want: $2"; echo "     got : $3"; fail=1; fi; }
run() { timeout 120 "$WINE" idmrs.exe "$@" 2>&1 | tr -d '\r'; }

for variant in ${VARIANTS:-plain dual}; do
    echo "== $variant interface"
    T=$(mktemp -d); export WINEPREFIX=$T/prefix
    D=""; [ $variant = dual ] && D=-DDUAL
    x86_64-w64-mingw32-widl $D -I/usr/include/wine/wine/windows -L/usr/lib/x86_64-linux-gnu/wine/x86_64-windows \
        -t -o "$T/idman.tlb" "$SRC/idman.idl" || exit 1
    x86_64-w64-mingw32-gcc $D -municode -O2 -o "$T/fake_idm.exe" "$SRC/server.c" -lole32 -loleaut32 -luuid -ladvapi32 || exit 1
    cp "$EXE" "$T/idmrs.exe"; cd "$T" || exit 1

    check "no IDM: refused" "not installed" "$(run http://h/a.zip)"
    timeout 120 "$WINE" fake_idm.exe /register "Z:${T//\//\\}\\idman.tlb" >/dev/null 2>&1 || { echo "register failed"; exit 1; }
    check "--check-com" "SendLinkToIDM2 : found, COM object created" "$(run --check-com)"
    out=$(run http://h/a.zip -p 'C:\windows' -o out.zip -r http://ref -C 'c=1' -D 'k=v' -U user -P pw -ua AGENT -c)
    check "send succeeds" "Link sent to IDM successfully." "$out"
    check "all 11 arguments in order" 'http://h/a.zip|http://ref|c=1|k=v|user|pw|C:\windows|out.zip|0|AGENT|<empty>|' "$(tail -1 calls.txt | tr -d '\r')"
    run 'http://h/b%20c.zip?x=1&y=2' -a >/dev/null
    check "add only (flag 2), path = cwd, URL intact" 'http://h/b%20c.zip?x=1&y=2||||||Z:' "$(tail -1 calls.txt)"
    check "add only flag" '|2|<empty>|<empty>|' "$(tail -1 calls.txt)"
    check "failure from IDM is reported" "SendLinkToIDM2 failed" "$(run http://h/fail.zip)"

    timeout 120 "$WINE" idmrs.exe http://h/fail.zip >/dev/null 2>&1
    check "failed send gives exit code 1" "rc=1" "rc=$?"

    "$WINE" idmrs.exe --server --port 18899 --jobs-file jobs.json >server.log 2>&1 &
    server=$!
    for _ in $(seq 150); do curl -s 127.0.0.1:18899/health >/dev/null && break; sleep 0.2; done
    curl -s -H 'Content-Type: application/json' -d '{"urls":["http://h/web.zip"],"cookie":{"a":"1","b":"2"},"path":"C:\\windows"}' \
        127.0.0.1:18899/send >/dev/null
    for _ in $(seq 100); do grep -q web.zip calls.txt && break; sleep 0.2; done; sleep 1
    check "agent/web panel worker thread" 'http://h/web.zip||a=1; b=2||||C:\windows||1|' "$(tail -1 calls.txt)"
    check "job marked done" '"status":"done"' "$(curl -s 127.0.0.1:18899/jobs)"
    kill $server 2>/dev/null
    timeout 60 wineserver -k 2>/dev/null || timeout 60 /usr/lib/wine/wineserver64 -k 2>/dev/null
    cd "$ROOT" || exit 1
    rm -rf "$T"
done
exit $fail
