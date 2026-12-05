#!/usr/bin/env bash
# sley#303 reachability probe: what does `sley fetch` do when a real git
# server answers a protocol v2 fetch with a thin pack?
#
# Usage: SLEY_BIN=/path/to/sley tests/probes/thin-pack-fetch-probe.sh [workdir]
#
# Starts git-daemon (git://) and a tiny CGI wrapper around git-http-backend
# (smart HTTP), both on 127.0.0.1 with free ports, and kills both by pid on
# exit. The server config sets uploadpack.packObjectsHook so the exact pack
# the server sent, and the pack-objects arguments (--thin), are captured
# server side. GIT_TRACE_PACKET on each server records the negotiated
# protocol version and the client's capabilities.
#
# Report only: prints per-transport results; exit status is 0 when the probe
# itself ran, regardless of the outcome it observed.
set -u

SLEY_BIN=${SLEY_BIN:?set SLEY_BIN to the sley binary}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${1:-$ROOT/target/probe-tmp/thinprobe}
GIT_CORE=$(git --exec-path)

rm -rf "$WORK"
mkdir -p "$WORK"
cd "$WORK" || exit 1

export GIT_AUTHOR_NAME=probe GIT_AUTHOR_EMAIL=probe@example.invalid
export GIT_COMMITTER_NAME=probe GIT_COMMITTER_EMAIL=probe@example.invalid
export GIT_CONFIG_NOSYSTEM=1
# Client-side global config: empty, so no user config leaks into sley or git.
: >"$WORK/client.gitconfig"
export GIT_CONFIG_GLOBAL="$WORK/client.gitconfig"

PIDS=()
cleanup() {
    for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null; done
    wait 2>/dev/null
}
trap cleanup EXIT

free_port() {
    python3 -I -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])'
}

# --- server repo -------------------------------------------------------------
git init -q -b main seed
# ~600 KiB of distinct lines: large enough that pack-objects deltas edits.
seq 1 60000 | sed 's/^/line number /' >seed/big.txt
git -C seed add big.txt
git -C seed commit -q -m base
git clone -q --bare seed srv.git

# Server-only global config: the pack-objects hook is honoured only from
# protected (global/system) config, so give the servers their own.
cat >"$WORK/hook.sh" <<EOF
#!/usr/bin/env bash
# invoked as: hook.sh git pack-objects <args>
n=\$(date +%s%N)
printf '%s\n' "\$*" >"$WORK/sent-\$n.args"
"\$@" | tee "$WORK/sent-\$n.pack"
exit \${PIPESTATUS[0]}
EOF
chmod +x "$WORK/hook.sh"
cat >"$WORK/server.gitconfig" <<EOF
[uploadpack]
	packObjectsHook = $WORK/hook.sh
[protocol]
	version = 2
EOF

# --- smart HTTP CGI wrapper --------------------------------------------------
cat >"$WORK/cgi.py" <<'EOF'
import os, subprocess, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT, PORT, BACKEND = sys.argv[1], int(sys.argv[2]), sys.argv[3]

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            out = b""
            while True:
                size = int(self.rfile.readline().strip().split(b";")[0], 16)
                if size == 0:
                    self.rfile.readline()
                    return out
                out += self.rfile.read(size)
                self.rfile.readline()
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""
    def run(self):
        path, _, query = self.path.partition("?")
        data = self.body()
        env = dict(os.environ)
        env.update(GIT_PROJECT_ROOT=ROOT, GIT_HTTP_EXPORT_ALL="1",
                   PATH_INFO=path, QUERY_STRING=query,
                   REQUEST_METHOD=self.command, REMOTE_ADDR="127.0.0.1",
                   CONTENT_LENGTH=str(len(data)),
                   CONTENT_TYPE=self.headers.get("Content-Type", ""))
        for h in ("Git-Protocol", "Content-Encoding"):
            if self.headers.get(h):
                env["HTTP_" + h.upper().replace("-", "_")] = self.headers[h]
        out = subprocess.run([BACKEND], input=data, env=env,
                             capture_output=True).stdout
        head, _, payload = out.partition(b"\r\n\r\n")
        if not _:
            head, _, payload = out.partition(b"\n\n")
        status, headers = 200, []
        for line in head.decode("latin1").splitlines():
            k, _, v = line.partition(":")
            if k.lower() == "status":
                status = int(v.strip().split()[0])
            elif k:
                headers.append((k, v.strip()))
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
    do_GET = do_POST = run

ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
EOF

HTTP_PORT=$(free_port)
GIT_PORT=$(free_port)

GIT_CONFIG_GLOBAL="$WORK/server.gitconfig" GIT_TRACE_PACKET="$WORK/trace-http.log" \
    python3 -I "$WORK/cgi.py" "$WORK" "$HTTP_PORT" "$GIT_CORE/git-http-backend" \
    >"$WORK/http-server.log" 2>&1 &
PIDS+=($!)
GIT_CONFIG_GLOBAL="$WORK/server.gitconfig" GIT_TRACE_PACKET="$WORK/trace-git.log" \
    "$GIT_CORE/git-daemon" --export-all --base-path="$WORK" --listen=127.0.0.1 \
    --port="$GIT_PORT" --reuseaddr >"$WORK/git-daemon.log" 2>&1 &
PIDS+=($!)

# Wait (bounded, ~5 s) for both listeners.
for _ in $(seq 50); do
    if python3 -I -c "import socket,sys
for p in sys.argv[1:]: socket.create_connection(('127.0.0.1',int(p)),0.2).close()" \
        "$HTTP_PORT" "$GIT_PORT" 2>/dev/null; then break; fi
    sleep 0.1
done

declare -A URL=(
    [http]="http://127.0.0.1:$HTTP_PORT/srv.git"
    [git]="git://127.0.0.1:$GIT_PORT/srv.git"
    [gitv2]="git://127.0.0.1:$GIT_PORT/srv.git"
)
# Which server trace each case writes to.
declare -A TRACE=([http]=http [git]=git [gitv2]=git)

section() { printf '\n===== %s =====\n' "$*"; }

for t in http git gitv2; do
    section "sley clone over $t: ${URL[$t]}"
    "$SLEY_BIN" clone -q "${URL[$t]}" "client-$t" 2>&1 | tail -n 5
    echo "exit=${PIPESTATUS[0]}"
    git -C "client-$t" rev-parse HEAD
done
# sley's git:// fetch speaks v0 unless protocol.version=2 is configured
# (crates/sley-remote/src/fetch.rs, `protocol_v2 || protocol.version == 2`),
# so the gitv2 case opts in explicitly to reach the v2 thin-pack request.
git -C client-gitv2 config protocol.version 2

# Small edit in the middle of the large blob, pushed to the server.
sed -i 's/^line number 30000$/line number 30000 EDITED/' seed/big.txt
git -C seed commit -q -am edit
git -C seed push -q "$WORK/srv.git" main
NEW=$(git -C srv.git rev-parse main)
echo "server main after edit: $NEW"

for t in http git gitv2; do
    c="client-$t"
    rm -f "$WORK"/sent-*.args "$WORK"/sent-*.pack
    : >"$WORK/trace-${TRACE[$t]}.log"
    ls "$c/.git/objects/pack" >"$WORK/packs-before-$t"
    section "sley fetch over $t"
    (cd "$c" && "$SLEY_BIN" fetch origin 2>&1 | tail -n 8; echo "exit=${PIPESTATUS[0]}")

    section "$t: server side (what was sent)"
    grep -hE '< (version|command|want|thin-pack|ofs-delta|have |done)|> version 2' \
        "$WORK/trace-${TRACE[$t]}.log" | sed 's/^.*packet: *//' | cut -c1-160 | head -n 12
    for a in "$WORK"/sent-*.args; do
        [ -e "$a" ] || { echo "no pack-objects invocation captured"; continue; }
        echo "pack-objects args: $(cat "$a")"
        p=${a%.args}.pack
        echo "sent pack bytes: $(wc -c <"$p")"
        # Index the sent pack in an empty repo: a thin pack has deltas whose
        # bases are not in the pack, so plain index-pack must fail.
        rm -rf "$WORK/empty.git"
        git init -q --bare "$WORK/empty.git"
        cp "$p" "$WORK/empty.git/sent.pack"
        git -C "$WORK/empty.git" index-pack sent.pack 2>&1 | tail -n 2
        echo "index-pack(no --fix-thin) exit=${PIPESTATUS[0]}"
    done

    section "$t: client result"
    echo "refs/remotes/origin/main: $(git -C "$c" rev-parse refs/remotes/origin/main 2>&1) (want $NEW)"
    echo "new pack files:"
    ls "$c/.git/objects/pack" | grep -vxF -f "$WORK/packs-before-$t" | sed 's/^/  /'
    for idx in "$c"/.git/objects/pack/*.idx; do
        grep -qxF "$(basename "$idx")" "$WORK/packs-before-$t" && continue
        echo "git verify-pack -v $(basename "$idx"):"
        git verify-pack -v "$idx" 2>&1 | grep -vE '^[0-9a-f]{40} ' | tail -n 6
        echo "verify-pack exit=${PIPESTATUS[0]}"
    done
    echo "git fsck --full:"
    git -C "$c" fsck --full 2>&1 | tail -n 6
    echo "git fsck exit=${PIPESTATUS[0]}"
    echo "sley fsck --full:"
    (cd "$c" && "$SLEY_BIN" fsck --full 2>&1 | tail -n 6; echo "sley fsck exit=${PIPESTATUS[0]}")
    echo "git cat-file new blob:"
    git -C "$c" cat-file -p "$NEW:big.txt" 2>&1 | grep -c EDITED
done

# --- range bundle (same installer as bundle-uri: sley_odb::install_bundle_pack)
# client-http still has only the base commit if its fetch was refused; a range
# bundle main~1..main is thin against that base.
section "range bundle: sley bundle unbundle (shared install_bundle_pack path)"
git -C seed bundle create -q "$WORK/range.bundle" main~1..main
python3 -I -c 'import sys;d=open(sys.argv[1],"rb").read();open(sys.argv[2],"wb").write(d[d.index(b"\n\n")+2:])' \
    "$WORK/range.bundle" "$WORK/range.pack"
rm -rf "$WORK/empty.git"
git init -q --bare "$WORK/empty.git"
cp "$WORK/range.pack" "$WORK/empty.git/range.pack"
git -C "$WORK/empty.git" index-pack range.pack 2>&1 | tail -n 2
echo "bundle pack index-pack(no --fix-thin) exit=${PIPESTATUS[0]}"
ls client-http/.git/objects/pack >"$WORK/packs-before-bundle"
(cd client-http && "$SLEY_BIN" bundle unbundle "$WORK/range.bundle" 2>&1 | tail -n 4; echo "sley unbundle exit=${PIPESTATUS[0]}")
echo "new pack files:"
ls client-http/.git/objects/pack | grep -vxF -f "$WORK/packs-before-bundle" | sed 's/^/  /'
for idx in client-http/.git/objects/pack/*.idx; do
    grep -qxF "$(basename "$idx")" "$WORK/packs-before-bundle" && continue
    git verify-pack -v "$idx" 2>&1 | grep -vE '^[0-9a-f]{40} ' | tail -n 4
    echo "verify-pack exit=${PIPESTATUS[0]}"
done
git -C client-http fsck --full 2>&1 | tail -n 4
echo "git fsck exit=${PIPESTATUS[0]}"

section done
